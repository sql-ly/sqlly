//! Recursive CTE <-> graph pattern rewrite (feature 16).
//!
//! Two directions:
//! - [`lower_graph_tables`]: every `GRAPH_TABLE (g MATCH … COLUMNS …)` in a
//!   statement becomes plain SQL over the graph's tables. Fixed hops become
//!   joins; a quantified hop (`{1,10}`, `+`, `*`) becomes a recursive CTE
//!   that walks the edge table with a depth counter. This is the fallback
//!   for engines without SQL/PGQ (MySQL, SQLite, older PostgreSQL) and for
//!   ones without path quantifiers (PostgreSQL 19 beta, SQL Server outside
//!   `SHORTEST_PATH`). Dialect rules: `WITH RECURSIVE` for PostgreSQL,
//!   MySQL and SQLite; plain `WITH` for SQL Server and Oracle; no `AS`
//!   before table aliases on Oracle; `OPTION (MAXRECURSION n)` on SQL Server
//!   past its default of 100.
//! - [`rewrite_recursive_cte`]: the common hand-written walk (anchor rows,
//!   `UNION ALL`, a step that joins the table to the CTE on a foreign key,
//!   an optional depth counter and cycle guard) becomes one quantified
//!   pattern over the property graph whose edge maps that foreign key. It
//!   says what it dropped, and refuses (with the reason) whenever the final
//!   query depends on something the pattern cannot give back, such as the
//!   depth column.
//!
//! Path semantics: the CTE walks with `UNION ALL` and a depth bound, which
//! is SQL/PGQ's default WALK mode with a bounded quantifier: one row per
//! path, cycles allowed up to the bound. Unbounded quantifiers get a cap
//! ([`FallbackOptions::unbounded_max`]) and a note.

use super::{
    NoteSeverity, SqlTok, TranslateNote, graph_sql_name, ident, line_count, pick_graph,
    qualified_sql_name, sql_tokens,
};
use serde::Serialize;
use sqlly_lang::graph::locate::find_graph_table_calls;
use sqlly_lang::graph::pattern::{
    EdgeDirection, EdgePattern, ElementFiller, GraphPattern, Ident, LabelExpr, LabelSlot,
    LabelSyntax, PathElement, PathPattern, Quantifier, Snippet, Span, VertexPattern,
    render_pattern,
};
use sqlly_lang::graph::{
    EdgeConnection, EdgeTable, PatternSyntax, PropertyGraph, TableRef, VertexTable, name_eq,
};
use sqlly_lang::sqlmodel::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FallbackOptions {
    /// Depth cap for `+`, `*` and `{n,}`.
    pub unbounded_max: u32,
}

impl Default for FallbackOptions {
    fn default() -> Self {
        Self { unbounded_max: 25 }
    }
}

/// A statement with its graph patterns lowered to plain SQL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PatternLowering {
    pub sql: String,
    pub notes: Vec<TranslateNote>,
    /// Graphs whose patterns were lowered (display names).
    pub graphs: Vec<String>,
    /// Whether a recursive CTE was needed (some hop was quantified).
    pub recursive: bool,
}

/// A recursive CTE rewritten as a graph pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CteRewrite {
    pub sql: String,
    pub notes: Vec<TranslateNote>,
    pub graph: String,
    /// CTE columns and guards the pattern does not need.
    pub dropped: Vec<String>,
    pub lines_before: usize,
    pub lines_after: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
pub enum CteRewriteError {
    #[error("the statement has no GRAPH_TABLE call")]
    NoGraphTable,
    #[error("the statement has no recursive CTE")]
    NoRecursiveCte,
    #[error("no property graph named {0} is known on this connection or in the script")]
    NoGraph(String),
    #[error("{0}")]
    Unsupported(String),
}

impl CteRewriteError {
    /// Stable key for `graph.convert.error.<key>`.
    pub fn key(&self) -> &'static str {
        match self {
            CteRewriteError::NoGraphTable => "no_graph_table",
            CteRewriteError::NoRecursiveCte => "no_recursive_cte",
            CteRewriteError::NoGraph(_) => "no_graph",
            CteRewriteError::Unsupported(_) => "unsupported",
        }
    }
}

fn unsupported(s: impl Into<String>) -> CteRewriteError {
    CteRewriteError::Unsupported(s.into())
}

// ---- detection --------------------------------------------------------

/// Does the statement contain a `GRAPH_TABLE` call?
pub fn looks_like_graph_table(statement: &str) -> bool {
    statement.to_ascii_lowercase().contains("graph_table")
        && !find_graph_table_calls(statement).is_empty()
}

/// Does the statement start with a CTE list containing a self-referencing
/// CTE?
pub fn looks_like_recursive_cte(statement: &str, dialect: Dialect) -> bool {
    let toks = sql_tokens(statement, dialect);
    parse_with(&toks).is_some_and(|w| w.ctes.iter().any(|c| c.recursive))
}

fn needs_recursive_keyword(d: Dialect) -> bool {
    matches!(d, Dialect::Postgres | Dialect::MySql | Dialect::Sqlite)
}

fn alias_kw(d: Dialect) -> &'static str {
    if d == Dialect::Oracle { " " } else { " AS " }
}

// ---- pattern -> SQL ---------------------------------------------------

/// Lower every `GRAPH_TABLE` call in `statement` to relational SQL for
/// `dialect`, using the matching graph from `graphs`.
pub fn lower_graph_tables(
    statement: &str,
    graphs: &[PropertyGraph],
    dialect: Dialect,
    opts: FallbackOptions,
) -> Result<PatternLowering, CteRewriteError> {
    let calls = find_graph_table_calls(statement);
    if calls.is_empty() {
        return Err(CteRewriteError::NoGraphTable);
    }
    let mut notes = Vec::new();
    let mut ctes: Vec<String> = Vec::new();
    let mut max_recursion = 0u32;
    let mut used_graphs = Vec::new();
    let mut quants: Vec<String> = Vec::new();
    // (span to replace, replacement)
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for call in &calls {
        if !call.closed {
            return Err(unsupported("The GRAPH_TABLE call is not closed."));
        }
        let name = call
            .graph_name
            .as_ref()
            .map(|(n, _)| n.clone())
            .ok_or_else(|| unsupported("The GRAPH_TABLE call names no graph."))?;
        if !call.pattern.is_ok() {
            return Err(unsupported("The MATCH pattern has errors; fix them first."));
        }
        let graph = graphs
            .iter()
            .find(|g| {
                name_eq(&g.qualified_name().display(), &unquote(&name))
                    || name_eq(&g.name, unquote(&name).rsplit('.').next().unwrap_or(""))
            })
            .ok_or_else(|| CteRewriteError::NoGraph(name.clone()))?;
        let columns_text = call
            .columns_span
            .map(|s| s.slice(statement).to_string())
            .unwrap_or_default();
        let lowered = lower_one(
            &call.pattern.pattern,
            call.pattern_span.slice(statement),
            &columns_text,
            graph,
            dialect,
            opts,
            ctes.len(),
            &mut notes,
        )?;
        max_recursion = max_recursion.max(lowered.max_depth);
        quants.extend(lowered.quantifiers.iter().cloned());
        ctes.extend(lowered.ctes);
        used_graphs.push(graph.qualified_name().display());
        let alias = if alias_follows(statement, call.span.end, dialect) {
            String::new()
        } else {
            format!("{}g", alias_kw(dialect))
        };
        edits.push((
            call.span.start,
            call.span.end,
            format!("(\n{}\n){alias}", indent(&lowered.select, "  ")),
        ));
    }
    let mut body = statement.to_string();
    for (s, e, r) in edits.iter().rev() {
        body.replace_range(*s..*e, r);
    }
    let recursive = !ctes.is_empty();
    if recursive {
        body = hoist_ctes(&body, &ctes, dialect);
        if dialect == Dialect::SqlServer && max_recursion > 100 {
            body = append_option(&body, &format!("OPTION (MAXRECURSION {max_recursion})"));
        }
    }
    let mut header = format!("-- SQLly: graph {} pattern", used_graphs.join(", "));
    if quants.is_empty() {
        header.push_str(" run as joins over its tables.");
    } else {
        header.push_str(&format!(
            " with {} run as a recursive CTE.",
            quants.join(", ")
        ));
    }
    let mut lines = vec![header];
    for n in &notes {
        lines.push(n.comment());
    }
    let (lead, rest) = split_leading_trivia(&body, dialect);
    let sql = format!("{lead}{}\n{rest}", lines.join("\n"));
    Ok(PatternLowering {
        sql,
        notes,
        graphs: used_graphs,
        recursive,
    })
}

fn unquote(s: &str) -> String {
    s.split('.')
        .map(|p| p.trim_matches(|c| c == '"' || c == '[' || c == ']' || c == '`'))
        .collect::<Vec<_>>()
        .join(".")
}

fn indent(s: &str, by: &str) -> String {
    s.lines()
        .map(|l| format!("{by}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Leading whitespace/comments of `body` (kept above the generated header).
fn split_leading_trivia(body: &str, dialect: Dialect) -> (String, String) {
    let toks = sql_tokens(body, dialect);
    let start = toks.first().map(|t| t.start).unwrap_or(body.len());
    let lead = body[..start].trim_end_matches([' ', '\t']);
    let lead = if lead.trim().is_empty() {
        String::new()
    } else {
        let mut l = lead.to_string();
        if !l.ends_with('\n') {
            l.push('\n');
        }
        l
    };
    (lead, body[start..].to_string())
}

/// Is there a table alias right after byte `at`?
fn alias_follows(statement: &str, at: usize, dialect: Dialect) -> bool {
    let toks = sql_tokens(&statement[at.min(statement.len())..], dialect);
    match toks.first() {
        Some(t) if t.is_word("as") => true,
        Some(t) if t.is_name() => !CLAUSE_WORDS.iter().any(|w| t.is_word(w)),
        _ => false,
    }
}

const CLAUSE_WORDS: &[&str] = &[
    "where",
    "group",
    "order",
    "having",
    "limit",
    "offset",
    "fetch",
    "join",
    "inner",
    "left",
    "right",
    "full",
    "cross",
    "on",
    "union",
    "except",
    "intersect",
    "window",
    "qualify",
    "option",
    "for",
    "natural",
];

/// Put CTE definitions at the head of the statement, merging with an
/// existing `WITH`.
fn hoist_ctes(body: &str, ctes: &[String], dialect: Dialect) -> String {
    let toks = sql_tokens(body, dialect);
    let defs = ctes.join(",\n");
    let kw = if needs_recursive_keyword(dialect) {
        "WITH RECURSIVE"
    } else {
        "WITH"
    };
    match toks.first() {
        Some(t) if t.is_word("with") => {
            let rec = toks.get(1).is_some_and(|x| x.is_word("recursive"));
            let after = if rec { toks[1].end } else { t.end };
            let head = if !rec && needs_recursive_keyword(dialect) {
                "WITH RECURSIVE".to_string()
            } else {
                body[t.start..after].to_string()
            };
            format!(
                "{}{head}\n{defs},\n{}",
                &body[..t.start],
                body[after..].trim_start()
            )
        }
        Some(t) => format!("{}{kw} {defs}\n{}", &body[..t.start], &body[t.start..]),
        None => body.to_string(),
    }
}

fn append_option(body: &str, option: &str) -> String {
    let trimmed = body.trim_end();
    match trimmed.strip_suffix(';') {
        Some(b) => format!("{}\n{option};", b.trim_end()),
        None => format!("{trimmed}\n{option}"),
    }
}

struct Lowered {
    select: String,
    ctes: Vec<String>,
    max_depth: u32,
    quantifiers: Vec<String>,
}

/// One endpoint's join columns: (edge-side expressions, vertex-side
/// column names).
struct EndCols {
    edge: Vec<String>,
    vertex: Vec<String>,
}

/// How an element table's columns are written: plain, or SQL Server graph
/// pseudo-columns (`$node_id`, `$from_id`, `$to_id`) compared as graph ids.
fn endpoint_cols(
    edge_alias: &str,
    ep: &sqlly_lang::graph::EdgeEndpoint,
    vertex: &VertexTable,
    is_source: bool,
    dialect: Dialect,
    carried: bool,
) -> Result<EndCols, CteRewriteError> {
    if ep.edge_columns.is_empty() {
        if dialect != Dialect::SqlServer {
            return Err(unsupported(format!(
                "The edge's endpoint columns for {} are not known.",
                vertex.alias
            )));
        }
        let col = if is_source { "$from_id" } else { "$to_id" };
        // Node ids compare directly in a join; through a CTE they travel
        // as graph ids (bigint), guarded by the table's object id.
        return Ok(if carried {
            EndCols {
                edge: vec![format!("GRAPH_ID_FROM_NODE_ID({edge_alias}.{col})")],
                vertex: vec!["$node_id".into()],
            }
        } else {
            EndCols {
                edge: vec![format!("{edge_alias}.{col}")],
                vertex: vec!["$node_id_raw".into()],
            }
        });
    }
    let vcols = if ep.vertex_columns.is_empty() {
        vertex.key.clone()
    } else {
        ep.vertex_columns.clone()
    };
    if vcols.len() != ep.edge_columns.len() || vcols.is_empty() {
        return Err(unsupported(format!(
            "The edge to {} does not say which vertex columns it references.",
            vertex.alias
        )));
    }
    Ok(EndCols {
        edge: ep
            .edge_columns
            .iter()
            .map(|c| format!("{edge_alias}.{}", ident(dialect, c)))
            .collect(),
        vertex: vcols,
    })
}

/// `alias.col` for a vertex column, or `GRAPH_ID_FROM_NODE_ID(alias.$node_id)`.
fn vcol(alias: &str, col: &str, dialect: Dialect) -> String {
    if col == "$node_id_raw" {
        format!("{alias}.$node_id")
    } else if col == "$node_id" {
        format!("GRAPH_ID_FROM_NODE_ID({alias}.$node_id)")
    } else {
        format!("{alias}.{}", ident(dialect, col))
    }
}

fn table_sql(t: &TableRef, dialect: Dialect) -> String {
    qualified_sql_name(t.schema.as_deref(), &t.name, dialect)
}

/// The quantifier as written in SQL/PGQ, for notes.
fn quant_text(q: &Quantifier) -> String {
    match (q.min, q.max) {
        (0, None) => "*".into(),
        (1, None) => "+".into(),
        (n, Some(m)) if n == m => format!("{{{n}}}"),
        (n, Some(m)) => format!("{{{n},{m}}}"),
        (n, None) => format!("{{{n},}}"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Orient {
    Forward,
    Backward,
    Either,
}

#[allow(clippy::too_many_arguments)]
fn lower_one(
    pattern: &GraphPattern,
    pattern_text: &str,
    columns_text: &str,
    g: &PropertyGraph,
    dialect: Dialect,
    opts: FallbackOptions,
    cte_base: usize,
    notes: &mut Vec<TranslateNote>,
) -> Result<Lowered, CteRewriteError> {
    let [path] = pattern.paths.as_slice() else {
        return Err(unsupported(
            "Only a single path pattern can be rewritten as SQL; split comma-separated paths first.",
        ));
    };
    if path.search.is_some() {
        return Err(unsupported(
            "Shortest-path searches have no recursive CTE form here.",
        ));
    }
    if path.variable.is_some() {
        return Err(unsupported("Path variables have no recursive CTE form."));
    }
    // V (E V)*
    let mut vertices: Vec<&VertexPattern> = Vec::new();
    let mut edges: Vec<&EdgePattern> = Vec::new();
    for (i, el) in path.elements.iter().enumerate() {
        match (i % 2, el) {
            (0, PathElement::Vertex(v)) => vertices.push(v),
            (1, PathElement::Edge(e)) => edges.push(e),
            (_, PathElement::Group(_)) => {
                return Err(unsupported(
                    "Parenthesised sub-paths have no recursive CTE form here; quantify a single edge instead.",
                ));
            }
            _ => {
                return Err(unsupported(
                    "The pattern must alternate vertices and edges.",
                ));
            }
        }
    }
    if vertices.len() != edges.len() + 1 {
        return Err(unsupported("The pattern must start and end with a vertex."));
    }
    let _ = pattern_text;

    // Candidate vertex tables per position.
    let label_of = |f: &ElementFiller| -> Result<Option<String>, CteRewriteError> {
        match f.label_expr() {
            None => Ok(None),
            Some(LabelExpr::Label(i)) => Ok(Some(i.name.clone())),
            Some(LabelExpr::Wildcard(_)) => Ok(None),
            Some(_) => Err(unsupported(
                "Label expressions (|, &, !) have no recursive CTE form here; use a single label.",
            )),
        }
    };
    let mut vsets: Vec<Vec<&VertexTable>> = Vec::new();
    for v in &vertices {
        let set = match label_of(&v.filler)? {
            Some(l) => g.vertex_tables_with_label(&l),
            None => g.vertex_tables.iter().collect(),
        };
        if set.is_empty() {
            return Err(unsupported(format!(
                "No vertex table in {} has the label {}.",
                g.qualified_name().display(),
                label_of(&v.filler)?.unwrap_or_default()
            )));
        }
        vsets.push(set);
    }
    // Hop options, narrowed until stable.
    type Opt<'a> = (&'a EdgeTable, &'a EdgeConnection, Orient);
    let mut hop_opts: Vec<Vec<Opt>> = vec![Vec::new(); edges.len()];
    for _ in 0..=edges.len() {
        for (i, e) in edges.iter().enumerate() {
            let tables: Vec<&EdgeTable> = match label_of(&e.filler)? {
                Some(l) => g.edge_tables_with_label(&l),
                None => g.edge_tables.iter().collect(),
            };
            let has =
                |set: &[&VertexTable], alias: &str| set.iter().any(|v| name_eq(&v.alias, alias));
            let mut opts_i = Vec::new();
            for t in tables {
                for c in &t.connections {
                    let fwd = has(&vsets[i], &c.source.vertex)
                        && has(&vsets[i + 1], &c.destination.vertex);
                    let bwd = has(&vsets[i], &c.destination.vertex)
                        && has(&vsets[i + 1], &c.source.vertex);
                    let o = match e.direction {
                        EdgeDirection::Right if fwd => Some(Orient::Forward),
                        EdgeDirection::Left if bwd => Some(Orient::Backward),
                        EdgeDirection::Any | EdgeDirection::Undirected => match (fwd, bwd) {
                            (true, true) => Some(Orient::Either),
                            (true, false) => Some(Orient::Forward),
                            (false, true) => Some(Orient::Backward),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(o) = o {
                        opts_i.push((t, c, o));
                    }
                }
            }
            // Narrow the vertex sets to the endpoints used.
            let ends = |o: &Opt, left: bool| -> Vec<String> {
                let (t, c, or) = o;
                let _ = t;
                let (l, r) = match or {
                    Orient::Forward => (
                        vec![c.source.vertex.clone()],
                        vec![c.destination.vertex.clone()],
                    ),
                    Orient::Backward => (
                        vec![c.destination.vertex.clone()],
                        vec![c.source.vertex.clone()],
                    ),
                    Orient::Either => (
                        vec![c.source.vertex.clone(), c.destination.vertex.clone()],
                        vec![c.source.vertex.clone(), c.destination.vertex.clone()],
                    ),
                };
                if left { l } else { r }
            };
            let left_ok: Vec<String> = opts_i.iter().flat_map(|o| ends(o, true)).collect();
            let right_ok: Vec<String> = opts_i.iter().flat_map(|o| ends(o, false)).collect();
            vsets[i].retain(|v| left_ok.iter().any(|a| name_eq(a, &v.alias)));
            vsets[i + 1].retain(|v| right_ok.iter().any(|a| name_eq(a, &v.alias)));
            hop_opts[i] = opts_i;
        }
    }
    for (i, opts_i) in hop_opts.iter().enumerate() {
        if opts_i.is_empty() {
            return Err(unsupported(format!(
                "Edge {} of the pattern matches no edge table between those vertices in {}.",
                i + 1,
                g.qualified_name().display()
            )));
        }
        if opts_i.len() > 1 {
            return Err(unsupported(format!(
                "Edge {} of the pattern matches {} edge tables; give it a label so one table is picked.",
                i + 1,
                opts_i.len()
            )));
        }
    }
    for (i, set) in vsets.iter().enumerate() {
        if set.len() != 1 {
            return Err(unsupported(format!(
                "Vertex {} of the pattern matches {} vertex tables; give it a label so one table is picked.",
                i + 1,
                set.len()
            )));
        }
    }

    // SQL aliases.
    let mut used: Vec<String> = pattern.variables().iter().map(|v| v.name.clone()).collect();
    let mut fresh = |p: &str| {
        let mut n = 1;
        loop {
            let c = format!("{p}{n}");
            if !used.iter().any(|u| name_eq(u, &c)) {
                used.push(c.clone());
                return c;
            }
            n += 1;
        }
    };
    let v_alias: Vec<String> = vertices
        .iter()
        .map(|v| {
            v.filler
                .variable
                .as_ref()
                .map(|i| i.name.clone())
                .unwrap_or_else(|| fresh("v"))
        })
        .collect();
    let e_alias: Vec<String> = edges
        .iter()
        .map(|e| {
            e.filler
                .variable
                .as_ref()
                .map(|i| i.name.clone())
                .unwrap_or_else(|| fresh("e"))
        })
        .collect();

    // Variables to their element tables, for property rewriting.
    let mut var_tables: Vec<(String, ElementRef)> = Vec::new();
    for (i, v) in vertices.iter().enumerate() {
        if v.filler.variable.is_some() {
            var_tables.push((v_alias[i].clone(), ElementRef::Vertex(vsets[i][0])));
        }
    }
    for (i, e) in edges.iter().enumerate() {
        if e.filler.variable.is_some() {
            let el = if e.quantifier.is_some() {
                ElementRef::Quantified
            } else {
                ElementRef::Edge(hop_opts[i][0].0)
            };
            var_tables.push((e_alias[i].clone(), el));
        }
    }
    let rewrite = |text: &str, rename: Option<(&str, &str)>| {
        rewrite_props(text, &var_tables, dialect, rename)
    };

    let mut from = String::new();
    let mut conds: Vec<String> = Vec::new();
    let mut ctes = Vec::new();
    let mut max_depth = 0u32;
    let mut quantifiers = Vec::new();
    let ak = alias_kw(dialect);
    let mut bound: Vec<String> = Vec::new();

    let v0 = vsets[0][0];
    from.push_str(&format!(
        "FROM {}{ak}{}",
        table_sql(&v0.table, dialect),
        ident(dialect, &v_alias[0])
    ));
    bound.push(v_alias[0].clone());
    for (i, v) in vertices.iter().enumerate() {
        if let Some(w) = element_conditions(&v.filler, &v_alias[i], dialect, &rewrite)? {
            conds.push(w);
        }
    }

    for (i, e) in edges.iter().enumerate() {
        let (et, conn, orient) = hop_opts[i][0];
        let left = vsets[i][0];
        let right = vsets[i + 1][0];
        let la = ident(dialect, &v_alias[i]);
        let ra = ident(dialect, &v_alias[i + 1]);
        let right_bound = bound.iter().any(|b| name_eq(b, &v_alias[i + 1]));
        // (near endpoint, far endpoint) in walking direction.
        let (near_ep, far_ep, near_is_src) = match orient {
            Orient::Backward => (&conn.destination, &conn.source, false),
            _ => (&conn.source, &conn.destination, true),
        };
        if let Some(q) = e.quantifier {
            if orient == Orient::Either {
                return Err(unsupported(
                    "A repeated hop in either direction has no recursive CTE form here; give the edge a direction.",
                ));
            }
            let cte = format!("hop{}", cte_base + ctes.len() + 1);
            let near = endpoint_cols("e", near_ep, left, near_is_src, dialect, true)?;
            let far = endpoint_cols("e", far_ep, right, !near_is_src, dialect, true)?;
            let n = near.vertex.len();
            let start_cols: Vec<String> = (1..=n).map(|k| format!("start_{k}")).collect();
            let end_cols: Vec<String> =
                (1..=far.vertex.len()).map(|k| format!("end_{k}")).collect();
            let max = match q.max {
                Some(m) => m,
                None => {
                    notes.push(TranslateNote::warning(
                        "unbounded_capped",
                        format!(
                            "{} has no upper bound; the recursive CTE stops at {} hops.",
                            quant_text(&q),
                            opts.unbounded_max
                        ),
                    ));
                    opts.unbounded_max.max(q.min)
                }
            };
            max_depth = max_depth.max(max);
            quantifiers.push(quant_text(&q));
            let mut col_list: Vec<String> = start_cols.clone();
            col_list.extend(end_cols.iter().cloned());
            col_list.push("depth".into());
            // Anchor: every left vertex (its element predicates applied),
            // at depth 0.
            let src_alias = "s";
            let anchor_keys: Vec<String> = near
                .vertex
                .iter()
                .map(|c| vcol(src_alias, c, dialect))
                .collect();
            let mut anchor = format!(
                "SELECT {}, {}, 0\n  FROM {}{ak}{src_alias}",
                anchor_keys.join(", "),
                anchor_keys.join(", "),
                table_sql(&left.table, dialect)
            );
            if let Some(w) =
                element_conditions(&vertices[i].filler, &v_alias[i], dialect, &|t, _| {
                    rewrite(t, Some((&v_alias[i], src_alias)))
                })?
            {
                anchor.push_str(&format!("\n  WHERE {w}"));
            }
            let same_cols = near.vertex.len() == far.vertex.len()
                && near
                    .vertex
                    .iter()
                    .zip(&far.vertex)
                    .all(|(a, b)| name_eq(a, b));
            if !name_eq(&left.alias, &right.alias) || !same_cols {
                return Err(unsupported(
                    "A repeated hop must lead back to the vertex table it starts from; this edge joins two different tables.",
                ));
            }
            // Step: follow one edge from the current end.
            let join: Vec<String> = near
                .edge
                .iter()
                .zip(&end_cols)
                .map(|(ec, h)| format!("{ec} = h.{h}"))
                .collect();
            if near.edge.len() != end_cols.len() {
                return Err(unsupported(
                    "A repeated hop must return to the same vertex table it starts from.",
                ));
            }
            let mut step_where = vec![format!("h.depth < {max}")];
            if dialect == Dialect::SqlServer && near_ep.edge_columns.is_empty() {
                let table = right.table.display().replace('\'', "''");
                for col in ["$from_id", "$to_id"] {
                    step_where.push(format!(
                        "OBJECT_ID_FROM_NODE_ID(e.{col}) = OBJECT_ID('{table}')"
                    ));
                }
            }
            let own = [(e_alias[i].clone(), ElementRef::Edge(et))];
            if let Some(w) = element_conditions(&e.filler, &e_alias[i], dialect, &|t, _| {
                rewrite_props(t, &own, dialect, Some((&e_alias[i], "e")))
            })? {
                step_where.push(w);
            }
            let starts: Vec<String> = start_cols.iter().map(|c| format!("h.{c}")).collect();
            let step = format!(
                "SELECT {}, {}, h.depth + 1\n  FROM {cte}{ak}h\n  JOIN {}{ak}e ON {}\n  WHERE {}",
                starts.join(", "),
                far.edge.join(", "),
                table_sql(&et.table, dialect),
                join.join(" AND "),
                step_where.join(" AND ")
            );
            ctes.push(format!(
                "{cte} ({}) AS (\n  {anchor}\n  UNION ALL\n  {step}\n)",
                col_list.join(", ")
            ));
            // Main query: left -> hop -> right.
            let h = fresh("h");
            let on_start: Vec<String> = near
                .vertex
                .iter()
                .zip(&start_cols)
                .map(|(c, s)| format!("{h}.{s} = {}", vcol(&la, c, dialect)))
                .collect();
            from.push_str(&format!(
                "\nJOIN {cte}{ak}{h} ON {}",
                on_start.join(" AND ")
            ));
            let on_end: Vec<String> = far
                .vertex
                .iter()
                .zip(&end_cols)
                .map(|(c, s)| format!("{} = {h}.{s}", vcol(&ra, c, dialect)))
                .collect();
            if right_bound {
                conds.extend(on_end);
            } else {
                from.push_str(&format!(
                    "\nJOIN {}{ak}{ra} ON {}",
                    table_sql(&right.table, dialect),
                    on_end.join(" AND ")
                ));
                bound.push(v_alias[i + 1].clone());
            }
            if q.min > 0 {
                conds.push(format!("{h}.depth >= {}", q.min));
            }
        } else {
            let ea = ident(dialect, &e_alias[i]);
            let src = endpoint_cols(
                &ea,
                &conn.source,
                g.vertex(&conn.source.vertex).unwrap_or(left),
                true,
                dialect,
                false,
            )?;
            let dst = endpoint_cols(
                &ea,
                &conn.destination,
                g.vertex(&conn.destination.vertex).unwrap_or(right),
                false,
                dialect,
                false,
            )?;
            let eqs = |ep: &EndCols, alias: &str| -> Vec<String> {
                ep.edge
                    .iter()
                    .zip(&ep.vertex)
                    .map(|(ec, vc)| format!("{ec} = {}", vcol(alias, vc, dialect)))
                    .collect()
            };
            let (edge_on, right_on) = match orient {
                Orient::Forward => (eqs(&src, &la).join(" AND "), eqs(&dst, &ra).join(" AND ")),
                Orient::Backward => (eqs(&dst, &la).join(" AND "), eqs(&src, &ra).join(" AND ")),
                Orient::Either => {
                    let a = eqs(&src, &la).join(" AND ");
                    let b = eqs(&dst, &la).join(" AND ");
                    let fwd = format!("{a} AND {}", eqs(&dst, &ra).join(" AND "));
                    let bwd = format!("{b} AND {}", eqs(&src, &ra).join(" AND "));
                    (format!("({a}) OR ({b})"), format!("({fwd}) OR ({bwd})"))
                }
            };
            from.push_str(&format!(
                "\nJOIN {}{ak}{ea} ON {edge_on}",
                table_sql(&et.table, dialect)
            ));
            if let Some(w) = element_conditions(&e.filler, &e_alias[i], dialect, &rewrite)? {
                conds.push(w);
            }
            if right_bound {
                conds.push(right_on);
            } else {
                from.push_str(&format!(
                    "\nJOIN {}{ak}{ra} ON {right_on}",
                    table_sql(&right.table, dialect)
                ));
                bound.push(v_alias[i + 1].clone());
            }
        }
    }
    if let Some(w) = &pattern.where_clause {
        conds.push(rewrite(&w.text, None)?);
    }

    // COLUMNS.
    let mut select_items = Vec::new();
    for item in split_columns(columns_text, dialect) {
        let (expr, alias) = item;
        let sql = rewrite(&expr, None)?;
        match alias {
            Some(a) => select_items.push(format!("{sql} AS {}", ident(dialect, &a))),
            None => select_items.push(sql),
        }
    }
    if select_items.is_empty() {
        return Err(unsupported("The GRAPH_TABLE call has no COLUMNS."));
    }
    let mut select = format!("SELECT {}\n{from}", select_items.join(", "));
    if !conds.is_empty() {
        select.push_str(&format!("\nWHERE {}", conds.join("\n  AND ")));
    }
    Ok(Lowered {
        select,
        ctes,
        max_depth,
        quantifiers,
    })
}

#[derive(Clone, Copy)]
enum ElementRef<'a> {
    Vertex(&'a VertexTable),
    Edge(&'a EdgeTable),
    /// An edge variable under a quantifier (a group variable).
    Quantified,
}

/// Rewrites `var.prop` text, optionally renaming one variable.
type PropRewrite<'a> = dyn Fn(&str, Option<(&str, &str)>) -> Result<String, CteRewriteError> + 'a;

/// Property maps and element WHERE of one element, for `alias`.
fn element_conditions(
    f: &ElementFiller,
    alias: &str,
    dialect: Dialect,
    rewrite: &PropRewrite<'_>,
) -> Result<Option<String>, CteRewriteError> {
    let mut out = Vec::new();
    for p in &f.properties {
        let text = format!(
            "{alias}.{} = {}",
            ident(dialect, &p.key.name),
            p.value.text.trim()
        );
        out.push(rewrite(&text, None)?);
    }
    if let Some(w) = &f.where_clause {
        out.push(rewrite(&w.text, None)?);
    }
    Ok((!out.is_empty()).then(|| out.join(" AND ")))
}

/// Rewrite `var.prop` references to `alias.column` (the property's column
/// in its element table). `rename` swaps one variable for another alias.
fn rewrite_props(
    text: &str,
    vars: &[(String, ElementRef<'_>)],
    dialect: Dialect,
    rename: Option<(&str, &str)>,
) -> Result<String, CteRewriteError> {
    let toks = sql_tokens(text, dialect);
    let mut out = String::new();
    let mut last = 0usize;
    let mut k = 0;
    while k < toks.len() {
        let t = &toks[k];
        let is_ref = t.is_name()
            && toks.get(k + 1).is_some_and(|d| d.is_punct("."))
            && toks.get(k + 2).is_some_and(SqlTok::is_name)
            && (k == 0 || !toks[k - 1].is_punct("."));
        if is_ref
            && !vars.iter().any(|(v, _)| name_eq(v, &t.value))
            && let Some((from, to)) = rename
            && name_eq(from, &t.value)
        {
            out.push_str(&text[last..t.start]);
            out.push_str(to);
            last = t.end;
            k += 1;
            continue;
        }
        if is_ref && let Some((var, el)) = vars.iter().find(|(v, _)| name_eq(v, &t.value)) {
            let prop = &toks[k + 2].value;
            let column = match el {
                ElementRef::Quantified => {
                    return Err(unsupported(format!(
                        "{var} repeats under a quantifier; its properties have no recursive CTE form here."
                    )));
                }
                ElementRef::Vertex(v) => property_column(&v.labels, prop)?,
                ElementRef::Edge(e) => property_column(&e.labels, prop)?,
            };
            let alias = match rename {
                Some((from, to)) if name_eq(from, var) => to.to_string(),
                _ => ident(dialect, var),
            };
            out.push_str(&text[last..t.start]);
            out.push_str(&format!("{alias}.{}", ident(dialect, &column)));
            last = toks[k + 2].end;
            k += 3;
            continue;
        }
        k += 1;
    }
    out.push_str(&text[last..]);
    Ok(out.trim().to_string())
}

/// The column behind property `prop` (its own name unless the label maps
/// it to an expression, which is refused).
fn property_column(
    labels: &[sqlly_lang::graph::LabelDef],
    prop: &str,
) -> Result<String, CteRewriteError> {
    for l in labels {
        if let Some(p) = l.properties.iter().find(|p| name_eq(&p.name, prop)) {
            return match &p.expression {
                None => Ok(p.name.clone()),
                Some(e)
                    if e.split('.').next_back().is_some_and(|c| {
                        c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    }) =>
                {
                    Ok(e.rsplit('.').next().unwrap_or(e).to_string())
                }
                Some(e) => Err(unsupported(format!(
                    "Property {prop} is computed ({e}); computed properties have no recursive CTE form here."
                ))),
            };
        }
    }
    Ok(prop.to_string())
}

/// COLUMNS items: (expression, alias). `a.name` with no alias keeps the
/// property name, as SQL/PGQ does.
fn split_columns(text: &str, dialect: Dialect) -> Vec<(String, Option<String>)> {
    let toks = sql_tokens(text, dialect);
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur: Vec<&SqlTok> = Vec::new();
    let mut flush = |cur: &mut Vec<&SqlTok>| {
        if cur.is_empty() {
            return;
        }
        let n = cur.len();
        let (expr, alias) = if n >= 3 && cur[n - 2].is_word("as") && cur[n - 1].is_name() {
            (&cur[..n - 2], Some(cur[n - 1].value.clone()))
        } else if n == 3 && cur[1].is_punct(".") {
            (&cur[..], Some(cur[2].value.clone()))
        } else {
            (&cur[..], None)
        };
        let s = expr.first().map(|t| t.start).unwrap_or(0);
        let e = expr.last().map(|t| t.end).unwrap_or(0);
        out.push((text[s..e].to_string(), alias));
        cur.clear();
    };
    for t in &toks {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        } else if t.is_punct(",") && depth == 0 {
            flush(&mut cur);
            continue;
        }
        cur.push(t);
    }
    flush(&mut cur);
    out
}

// ---- recursive CTE -> pattern ------------------------------------------

#[derive(Debug, Clone)]
struct CteDef {
    name: String,
    columns: Vec<String>,
    /// Token range of the body (inside the parens).
    body: std::ops::Range<usize>,
    /// Token range of the whole definition (name through closing paren).
    whole: std::ops::Range<usize>,
    recursive: bool,
}

#[derive(Debug)]
struct WithList {
    /// Token index of WITH.
    with_at: usize,
    ctes: Vec<CteDef>,
    /// Token index where the main statement starts.
    main_at: usize,
}

fn parse_with(toks: &[SqlTok]) -> Option<WithList> {
    let with_at = 0;
    if !toks.first()?.is_word("with") {
        return None;
    }
    let mut i = 1;
    if toks.get(i)?.is_word("recursive") {
        i += 1;
    }
    let mut ctes = Vec::new();
    loop {
        let start = i;
        let name = toks.get(i).filter(|t| t.is_name())?.value.clone();
        i += 1;
        let mut columns = Vec::new();
        if toks.get(i)?.is_punct("(") {
            let close = close_paren(toks, i)?;
            columns = toks[i + 1..close]
                .iter()
                .filter(|t| t.is_name())
                .map(|t| t.value.clone())
                .collect();
            i = close + 1;
        }
        if !toks.get(i)?.is_word("as") {
            return None;
        }
        i += 1;
        // MATERIALIZED / NOT MATERIALIZED
        if toks.get(i)?.is_word("not") {
            i += 1;
        }
        if toks.get(i)?.is_word("materialized") {
            i += 1;
        }
        if !toks.get(i)?.is_punct("(") {
            return None;
        }
        let close = close_paren(toks, i)?;
        let body = i + 1..close;
        let recursive = toks[body.clone()]
            .iter()
            .any(|t| t.is_name() && name_eq(&t.value, &name));
        ctes.push(CteDef {
            name,
            columns,
            body,
            whole: start..close + 1,
            recursive,
        });
        i = close + 1;
        if toks.get(i).is_some_and(|t| t.is_punct(",")) {
            i += 1;
            continue;
        }
        break;
    }
    Some(WithList {
        with_at,
        ctes,
        main_at: i,
    })
}

fn close_paren(toks: &[SqlTok], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (k, t) in toks.iter().enumerate().skip(open) {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
            if depth == 0 {
                return Some(k);
            }
        }
    }
    None
}

/// Split a token range at depth-0 `word` (or a sequence like UNION ALL).
fn split_at_words(
    toks: &[SqlTok],
    range: std::ops::Range<usize>,
    words: &[&str],
) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = range.start;
    let mut k = range.start;
    while k < range.end {
        let t = &toks[k];
        if t.is_punct("(") || t.is_punct("[") {
            depth += 1;
        } else if t.is_punct(")") || t.is_punct("]") {
            depth -= 1;
        } else if depth == 0
            && words.iter().enumerate().all(|(j, w)| {
                toks.get(k + j)
                    .is_some_and(|x| x.is_word(w) || x.is_punct(w))
                    && k + j < range.end
            })
        {
            out.push(start..k);
            k += words.len();
            start = k;
            continue;
        }
        k += 1;
    }
    out.push(start..range.end);
    out
}

#[derive(Debug, Clone)]
struct SelItem {
    expr: std::ops::Range<usize>,
    alias: Option<String>,
}

#[derive(Debug, Clone)]
struct FromItem {
    table: TableRef,
    alias: String,
    on: Option<std::ops::Range<usize>>,
}

#[derive(Debug, Clone)]
struct Select {
    items: Vec<SelItem>,
    from: Vec<FromItem>,
    filter: Option<std::ops::Range<usize>>,
}

fn parse_select(toks: &[SqlTok], range: std::ops::Range<usize>) -> Result<Select, CteRewriteError> {
    let r = range.clone();
    if r.is_empty() || !toks[r.start].is_word("select") {
        return Err(unsupported(
            "Each half of the recursive CTE must be a plain SELECT.",
        ));
    }
    let parts = split_at_words(toks, r.start + 1..r.end, &["from"]);
    let [items_r, rest] = parts.as_slice() else {
        return Err(unsupported(
            "Each half of the recursive CTE must be SELECT … FROM ….",
        ));
    };
    let mut items = Vec::new();
    for it in split_at_words(toks, items_r.clone(), &[","]) {
        let it = trim_commas(toks, it);
        if it.is_empty() {
            continue;
        }
        let n = it.end;
        if it.len() >= 3 && toks[n - 2].is_word("as") && toks[n - 1].is_name() {
            items.push(SelItem {
                expr: it.start..n - 2,
                alias: Some(toks[n - 1].value.clone()),
            });
        } else {
            items.push(SelItem {
                expr: it,
                alias: None,
            });
        }
    }
    // FROM … [WHERE …]
    let pieces = split_at_words(toks, rest.clone(), &["where"]);
    let (from_r, filter) = match pieces.as_slice() {
        [f] => (f.clone(), None),
        [f, w] => (f.clone(), Some(w.clone())),
        _ => return Err(unsupported("A CTE half has more than one WHERE.")),
    };
    for w in ["group", "order", "having", "limit", "fetch", "offset"] {
        if toks[from_r.clone()].iter().any(|t| t.is_word(w))
            || filter
                .as_ref()
                .is_some_and(|f| toks[f.clone()].iter().any(|t| t.is_word(w)))
        {
            return Err(unsupported(format!(
                "A CTE half uses {}; only SELECT, FROM, JOIN and WHERE can be rewritten.",
                w.to_ascii_uppercase()
            )));
        }
    }
    let mut from = Vec::new();
    let mut k = from_r.start;
    let mut pending_on = false;
    while k < from_r.end {
        let t = &toks[k];
        if t.is_punct(",") || t.is_word("inner") || t.is_word("cross") {
            k += 1;
            continue;
        }
        if t.is_word("join") {
            pending_on = true;
            k += 1;
            continue;
        }
        if t.is_word("left") || t.is_word("right") || t.is_word("full") {
            return Err(unsupported(
                "Outer joins in a recursive CTE cannot be rewritten.",
            ));
        }
        if t.is_word("on") {
            // ON runs to the next JOIN / comma at depth 0.
            let mut j = k + 1;
            let mut depth = 0;
            while j < from_r.end {
                let x = &toks[j];
                if x.is_punct("(") {
                    depth += 1;
                } else if x.is_punct(")") {
                    depth -= 1;
                } else if depth == 0 && (x.is_word("join") || x.is_word("inner") || x.is_punct(","))
                {
                    break;
                }
                j += 1;
            }
            if let Some(last) = from.last_mut() {
                let last: &mut FromItem = last;
                last.on = Some(k + 1..j);
            }
            k = j;
            continue;
        }
        if t.is_name() {
            // [schema.]table [AS] alias
            let mut table = TableRef::new(None, &t.value);
            let mut j = k + 1;
            if toks.get(j).is_some_and(|x| x.is_punct("."))
                && toks.get(j + 1).is_some_and(SqlTok::is_name)
            {
                table = TableRef::new(Some(&t.value), &toks[j + 1].value);
                j += 2;
            }
            if toks.get(j).is_some_and(|x| x.is_word("as")) {
                j += 1;
            }
            let alias = match toks.get(j) {
                Some(x)
                    if j < from_r.end
                        && x.is_name()
                        && !["on", "join", "inner", "where", "left", "right", "cross"]
                            .iter()
                            .any(|w| x.is_word(w)) =>
                {
                    j += 1;
                    x.value.clone()
                }
                _ => table.name.clone(),
            };
            let _ = pending_on;
            pending_on = false;
            from.push(FromItem {
                table,
                alias,
                on: None,
            });
            k = j;
            continue;
        }
        return Err(unsupported(
            "The FROM clause of the recursive CTE is not a plain list of tables.",
        ));
    }
    Ok(Select {
        items,
        from,
        filter,
    })
}

fn trim_commas(toks: &[SqlTok], mut r: std::ops::Range<usize>) -> std::ops::Range<usize> {
    while r.start < r.end && toks[r.start].is_punct(",") {
        r.start += 1;
    }
    r
}

/// Conjuncts of a condition (split at depth-0 AND).
fn conjuncts(toks: &[SqlTok], r: std::ops::Range<usize>) -> Vec<std::ops::Range<usize>> {
    split_at_words(toks, r, &["and"])
        .into_iter()
        .filter(|c| !c.is_empty())
        .collect()
}

/// `a.x = b.y` → ((a, x), (b, y)).
fn column_eq(
    toks: &[SqlTok],
    r: &std::ops::Range<usize>,
) -> Option<((String, String), (String, String))> {
    let t = &toks[r.clone()];
    if t.len() == 7
        && t[0].is_name()
        && t[1].is_punct(".")
        && t[2].is_name()
        && t[3].is_punct("=")
        && t[4].is_name()
        && t[5].is_punct(".")
        && t[6].is_name()
    {
        return Some((
            (t[0].value.clone(), t[2].value.clone()),
            (t[4].value.clone(), t[6].value.clone()),
        ));
    }
    None
}

/// `a.x` → (a, x).
fn column_ref(toks: &[SqlTok], r: &std::ops::Range<usize>) -> Option<(String, String)> {
    let t = &toks[r.clone()];
    (t.len() == 3 && t[0].is_name() && t[1].is_punct(".") && t[2].is_name())
        .then(|| (t[0].value.clone(), t[2].value.clone()))
}

fn text_of(src: &str, toks: &[SqlTok], r: &std::ops::Range<usize>) -> String {
    if r.is_empty() {
        return String::new();
    }
    src[toks[r.start].start..toks[r.end - 1].end].to_string()
}

/// Every name token in `r` that is qualified by `alias` (`alias.col`).
fn qualifiers_in(toks: &[SqlTok], r: &std::ops::Range<usize>) -> Vec<String> {
    let mut out = Vec::new();
    for k in r.clone() {
        if toks[k].is_name() && toks.get(k + 1).is_some_and(|d| d.is_punct(".")) && k + 1 < r.end {
            out.push(toks[k].value.clone());
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ColRole {
    /// The walked vertex's column.
    Vertex(String),
    /// Depth counter starting at `.0`.
    Depth(i64),
    /// Path accumulator or anything else derived.
    Other,
}

fn same_table(a: &TableRef, b: &TableRef) -> bool {
    name_eq(&a.name, &b.name)
        && match (&a.schema, &b.schema) {
            (Some(x), Some(y)) => name_eq(x, y),
            _ => true,
        }
}

/// Rewrite the recursive CTE at the head of `statement` as a graph pattern.
pub fn rewrite_recursive_cte(
    statement: &str,
    graphs: &[PropertyGraph],
    dialect: Dialect,
) -> Result<CteRewrite, CteRewriteError> {
    if dialect == Dialect::SqlServer {
        return Err(unsupported(
            "SQL Server has no SQL/PGQ GRAPH_TABLE to rewrite into; its graph tables use MATCH.",
        ));
    }
    let lead_end = sql_tokens(statement, dialect)
        .first()
        .map(|t| t.start)
        .unwrap_or(0);
    let src = &statement[lead_end..];
    let toks = sql_tokens(src, dialect);
    let with = parse_with(&toks).ok_or(CteRewriteError::NoRecursiveCte)?;
    let recs: Vec<&CteDef> = with.ctes.iter().filter(|c| c.recursive).collect();
    let [cte] = recs.as_slice() else {
        return Err(if recs.is_empty() {
            CteRewriteError::NoRecursiveCte
        } else {
            unsupported("Only one recursive CTE per statement can be rewritten.")
        });
    };
    let halves = split_at_words(&toks, cte.body.clone(), &["union", "all"]);
    let [anchor_r, step_r] = halves.as_slice() else {
        return Err(unsupported(
            "The recursive CTE must be one anchor SELECT, UNION ALL, and one recursive SELECT.",
        ));
    };
    let anchor = parse_select(&toks, anchor_r.clone())?;
    let step = parse_select(&toks, step_r.clone())?;
    if anchor.items.len() != step.items.len() {
        return Err(unsupported(
            "The anchor and recursive SELECTs return different column counts.",
        ));
    }
    // CTE column names.
    let names: Vec<String> = if !cte.columns.is_empty() {
        cte.columns.clone()
    } else {
        anchor
            .items
            .iter()
            .map(|i| {
                i.alias.clone().unwrap_or_else(|| {
                    toks[i.expr.clone()]
                        .last()
                        .map(|t| t.value.clone())
                        .unwrap_or_default()
                })
            })
            .collect()
    };
    if names.len() != step.items.len() {
        return Err(unsupported(
            "The CTE's column list does not match its SELECTs.",
        ));
    }

    // The recursive step: one table joined to the CTE.
    let (cte_from, table_from): (Vec<&FromItem>, Vec<&FromItem>) = step
        .from
        .iter()
        .partition(|f| f.table.schema.is_none() && name_eq(&f.table.name, &cte.name));
    let ([c], [x]) = (cte_from.as_slice(), table_from.as_slice()) else {
        return Err(unsupported(
            "The recursive SELECT must join exactly one table to the CTE.",
        ));
    };
    let mut step_conds: Vec<std::ops::Range<usize>> = Vec::new();
    for f in &step.from {
        if let Some(on) = &f.on {
            step_conds.extend(conjuncts(&toks, on.clone()));
        }
    }
    if let Some(w) = &step.filter {
        step_conds.extend(conjuncts(&toks, w.clone()));
    }

    // Column roles from the step's items.
    let mut roles: Vec<ColRole> = Vec::new();
    for (i, it) in step.items.iter().enumerate() {
        let role = match column_ref(&toks, &it.expr) {
            Some((q, col)) if name_eq(&q, &x.alias) => ColRole::Vertex(col),
            _ => {
                let t = &toks[it.expr.clone()];
                let is_inc = t.len() == 5
                    && t[0].is_name()
                    && name_eq(&t[0].value, &c.alias)
                    && t[2].is_name()
                    && name_eq(&t[2].value, &names[i])
                    && t[3].is_punct("+")
                    && t[4].raw == "1";
                let start = toks[anchor.items[i].expr.clone()]
                    .first()
                    .filter(|_| anchor.items[i].expr.len() == 1)
                    .and_then(|t| t.raw.parse::<i64>().ok());
                match (is_inc, start) {
                    (true, Some(s)) => ColRole::Depth(s),
                    _ => ColRole::Other,
                }
            }
        };
        roles.push(role);
    }
    let col_index = |name: &str| names.iter().position(|n| name_eq(n, name));

    // Find the join `x.fk = c.k` and classify the other conditions.
    let mut join: Option<(String, String)> = None; // (x column, cte column)
    let mut depth_limit: Option<(String, i64, bool)> = None; // (col, N, inclusive)
    let mut dropped_guards: Vec<String> = Vec::new();
    for r in &step_conds {
        if let Some(((qa, ca), (qb, cb))) = column_eq(&toks, r) {
            let pair = if name_eq(&qa, &x.alias) && name_eq(&qb, &c.alias) {
                Some((ca.clone(), cb.clone()))
            } else if name_eq(&qb, &x.alias) && name_eq(&qa, &c.alias) {
                Some((cb.clone(), ca.clone()))
            } else {
                None
            };
            if let Some(p) = pair {
                if join.is_some() {
                    return Err(unsupported(
                        "The recursive step joins on more than one column.",
                    ));
                }
                join = Some(p);
                continue;
            }
        }
        // c.depth < N / c.depth <= N
        let t = &toks[r.clone()];
        if t.len() == 5
            && name_eq(&t[0].value, &c.alias)
            && t[1].is_punct(".")
            && (t[3].is_punct("<") || t[3].is_punct("<="))
            && let Some(i) = col_index(&t[2].value)
            && matches!(roles[i], ColRole::Depth(_))
            && let Ok(n) = t[4].raw.parse::<i64>()
        {
            depth_limit = Some((names[i].clone(), n, t[3].raw == "<="));
            continue;
        }
        // Anything over the CTE's derived columns is a cycle guard.
        let quals = qualifiers_in(&toks, r);
        let touches_other = (0..names.len()).any(|i| {
            roles[i] == ColRole::Other
                && t.iter()
                    .any(|tok| tok.is_name() && name_eq(&tok.value, &names[i]))
        });
        if touches_other
            && quals
                .iter()
                .all(|q| name_eq(q, &c.alias) || name_eq(q, &x.alias))
        {
            dropped_guards.push(text_of(src, &toks, r));
            continue;
        }
        return Err(unsupported(format!(
            "The recursive step filters on {}; only the join, a depth limit and a cycle guard can be rewritten.",
            text_of(src, &toks, r)
        )));
    }
    let Some((fk, prev_col)) = join else {
        return Err(unsupported(
            "The recursive step does not join the table to the CTE on a column.",
        ));
    };
    let prev_idx = col_index(&prev_col)
        .ok_or_else(|| unsupported(format!("{prev_col} is not a column of the CTE.")))?;
    let ColRole::Vertex(prev_vertex_col) = roles[prev_idx].clone() else {
        return Err(unsupported(format!(
            "{prev_col} is not a column the walk carries from the table."
        )));
    };

    // Find the graph edge: table x carries a foreign key `fk` to the
    // previous row's `prev_vertex_col`.
    let mut found: Vec<(&PropertyGraph, &EdgeTable, &VertexTable, bool)> = Vec::new();
    for g in graphs {
        for v in &g.vertex_tables {
            if !same_table(&v.table, &x.table) {
                continue;
            }
            for e in &g.edge_tables {
                for conn in &e.connections {
                    // (P = endpoint holding fk, Q = endpoint that is the row itself)
                    for (p, q, p_is_dest) in [
                        (&conn.destination, &conn.source, true),
                        (&conn.source, &conn.destination, false),
                    ] {
                        let p_ok = p.edge_columns.len() == 1
                            && name_eq(&p.edge_columns[0], &fk)
                            && name_eq(&p.vertex, &v.alias)
                            && {
                                let vc = if p.vertex_columns.is_empty() {
                                    &v.key
                                } else {
                                    &p.vertex_columns
                                };
                                vc.len() == 1 && name_eq(&vc[0], &prev_vertex_col)
                            };
                        let q_ok =
                            name_eq(&q.vertex, &v.alias) && same_table(&e.table, &v.table) && {
                                let vc = if q.vertex_columns.is_empty() {
                                    &v.key
                                } else {
                                    &q.vertex_columns
                                };
                                q.edge_columns.len() == vc.len()
                                    && q.edge_columns.iter().zip(vc).all(|(a, b)| name_eq(a, b))
                            };
                        if p_ok && q_ok {
                            found.push((g, e, v, p_is_dest));
                        }
                    }
                }
            }
        }
    }
    let (graph, edge, vertex, prev_is_dest) = match found.as_slice() {
        [] => {
            return Err(CteRewriteError::NoGraph(format!(
                "with an edge on {}.{fk}",
                x.table.display()
            )));
        }
        [one] => *one,
        many => {
            // Prefer a graph the statement names elsewhere; else the first.
            let picked = pick_graph(
                &many.iter().map(|m| m.0.clone()).collect::<Vec<_>>(),
                None,
                &[],
            )
            .map(|(g, _)| g.name.clone());
            *many
                .iter()
                .find(|m| picked.as_deref().is_some_and(|p| name_eq(&m.0.name, p)))
                .unwrap_or(&many[0])
        }
    };

    // Anchor: either the start vertex itself, or its children via a self join.
    let vlabel = vertex
        .labels
        .first()
        .map(|l| l.name.clone())
        .unwrap_or_else(|| vertex.alias.clone());
    let elabel = edge
        .labels
        .first()
        .map(|l| l.name.clone())
        .unwrap_or_else(|| edge.alias.clone());
    let props: Vec<String> = vertex
        .labels
        .iter()
        .flat_map(|l| l.properties.iter().map(|p| p.name.clone()))
        .collect();
    let check_props = |cond: &std::ops::Range<usize>, alias: &str| -> Result<(), CteRewriteError> {
        if props.is_empty() {
            return Ok(());
        }
        let t = &toks[cond.clone()];
        for k in 0..t.len() {
            if t[k].is_name()
                && name_eq(&t[k].value, alias)
                && t.get(k + 1).is_some_and(|d| d.is_punct("."))
                && let Some(col) = t.get(k + 2)
                && !props.iter().any(|p| name_eq(p, &col.value))
            {
                return Err(unsupported(format!(
                    "{}.{} is not a property of label {vlabel}, so the pattern cannot filter on it.",
                    alias, col.value
                )));
            }
        }
        Ok(())
    };
    let anchor_conds: Vec<std::ops::Range<usize>> = {
        let mut v = Vec::new();
        for f in &anchor.from {
            if let Some(on) = &f.on {
                v.extend(conjuncts(&toks, on.clone()));
            }
        }
        if let Some(w) = &anchor.filter {
            v.extend(conjuncts(&toks, w.clone()));
        }
        v
    };
    let (start_var, end_var, start_where, min_hops): (String, String, Vec<String>, u32);
    match anchor.from.as_slice() {
        [a] if same_table(&a.table, &vertex.table) => {
            // `WHERE e.fk = <value>` alone: the children of that vertex.
            let child_of = match anchor_conds.as_slice() {
                [only] => {
                    let t = &toks[only.clone()];
                    (t.len() >= 5
                        && name_eq(&t[0].value, &a.alias)
                        && t[1].is_punct(".")
                        && name_eq(&t[2].value, &fk)
                        && t[3].is_punct("="))
                    .then(|| text_of(src, &toks, &(only.start + 4..only.end)))
                }
                _ => None,
            };
            match child_of {
                Some(value) => {
                    start_var = "parent".into();
                    end_var = a.alias.clone();
                    start_where = vec![format!(
                        "parent.{} = {value}",
                        ident(dialect, &prev_vertex_col)
                    )];
                    min_hops = 1;
                }
                None => {
                    for cnd in &anchor_conds {
                        check_props(cnd, &a.alias)?;
                    }
                    start_var = if name_eq(&a.alias, "root") {
                        "start".into()
                    } else {
                        "root".into()
                    };
                    end_var = a.alias.clone();
                    start_where = anchor_conds
                        .iter()
                        .map(|cnd| rename_alias(src, &toks, cnd, &a.alias, &start_var))
                        .collect();
                    min_hops = 0;
                }
            }
        }
        [a, b] if same_table(&a.table, &vertex.table) && same_table(&b.table, &vertex.table) => {
            // One side is the child row (projected), the other the start.
            let projects = |f: &FromItem| {
                anchor
                    .items
                    .iter()
                    .any(|i| column_ref(&toks, &i.expr).is_some_and(|(q, _)| name_eq(&q, &f.alias)))
            };
            let (child, start) = if projects(a) { (a, b) } else { (b, a) };
            let mut joined = false;
            let mut sw = Vec::new();
            for cnd in &anchor_conds {
                if let Some(((qa, ca), (qb, cb))) = column_eq(&toks, cnd) {
                    let link = (name_eq(&qa, &child.alias)
                        && name_eq(&ca, &fk)
                        && name_eq(&qb, &start.alias)
                        && name_eq(&cb, &prev_vertex_col))
                        || (name_eq(&qb, &child.alias)
                            && name_eq(&cb, &fk)
                            && name_eq(&qa, &start.alias)
                            && name_eq(&ca, &prev_vertex_col));
                    if link {
                        joined = true;
                        continue;
                    }
                }
                let quals = qualifiers_in(&toks, cnd);
                if quals.iter().all(|q| name_eq(q, &start.alias)) {
                    check_props(cnd, &start.alias)?;
                    sw.push(text_of(src, &toks, cnd));
                } else {
                    return Err(unsupported(format!(
                        "The anchor filters the first rows themselves ({}); only the starting row can be filtered.",
                        text_of(src, &toks, cnd)
                    )));
                }
            }
            if !joined {
                return Err(unsupported(format!(
                    "The anchor does not join {} to its parent on {fk}.",
                    child.alias
                )));
            }
            start_var = start.alias.clone();
            end_var = child.alias.clone();
            start_where = sw;
            min_hops = 1;
        }
        _ => {
            return Err(unsupported(
                "The anchor must read the walked table alone, or joined once to itself.",
            ));
        }
    }
    if name_eq(&start_var, &end_var) {
        return Err(unsupported("The anchor's aliases clash."));
    }
    // Anchor items must be the same vertex columns the step carries.
    for (i, it) in anchor.items.iter().enumerate() {
        if let ColRole::Vertex(col) = &roles[i] {
            let ok = column_ref(&toks, &it.expr).is_some_and(|(_, c2)| name_eq(&c2, col));
            if !ok {
                return Err(unsupported(format!(
                    "The anchor's {} is not the same column the recursive step carries.",
                    names[i]
                )));
            }
        }
    }

    // Quantifier.
    let max_hops: Option<u32> = match &depth_limit {
        Some((col, n, inclusive)) => {
            let i = col_index(col).unwrap_or(0);
            let ColRole::Depth(d0) = roles[i] else {
                return Err(unsupported("The depth limit is not on the depth counter."));
            };
            let top = if *inclusive { n + 1 } else { *n };
            let hops = i64::from(min_hops) + (top - d0);
            if hops < i64::from(min_hops) {
                return Err(unsupported(
                    "The depth limit stops the walk before its first step.",
                ));
            }
            Some(u32::try_from(hops).map_err(|_| unsupported("The depth limit is too large."))?)
        }
        None => None,
    };

    // Final query: where it reads the CTE, and which columns it uses.
    let main = with.main_at..toks.len();
    let mut refs = Vec::new();
    for k in main.clone() {
        let t = &toks[k];
        if t.is_name() && name_eq(&t.value, &cte.name) {
            let prev = k.checked_sub(1).map(|p| &toks[p]);
            let after_dot = prev.is_some_and(|p| p.is_punct("."));
            let before_dot = toks.get(k + 1).is_some_and(|n| n.is_punct("."));
            if !after_dot && !before_dot {
                refs.push(k);
            }
        }
    }
    let [ref_at] = refs.as_slice() else {
        return Err(unsupported(
            "The final query must read the recursive CTE exactly once.",
        ));
    };
    let ref_at = *ref_at;
    let mut used_cols: Vec<usize> = Vec::new();
    let star = toks[main.clone()].iter().any(|t| t.is_punct("*"));
    for (i, n) in names.iter().enumerate() {
        let used = star
            || toks[main.clone()]
                .iter()
                .enumerate()
                .any(|(k, t)| t.is_name() && name_eq(&t.value, n) && with.main_at + k != ref_at);
        if used {
            used_cols.push(i);
        }
    }
    let mut dropped: Vec<String> = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let used = used_cols.contains(&i);
        match &roles[i] {
            ColRole::Vertex(_) => {}
            ColRole::Depth(_) | ColRole::Other if used => {
                return Err(unsupported(format!(
                    "The final query uses {n}, which a graph pattern has no column for; keep the CTE or drop {n} first."
                )));
            }
            _ => dropped.push(n.clone()),
        }
    }
    if !dropped_guards.is_empty() {
        dropped.push("cycle guard".into());
    }

    // COLUMNS.
    let mut cols = Vec::new();
    for &i in &used_cols {
        if let ColRole::Vertex(col) = &roles[i] {
            if !props.is_empty() && !props.iter().any(|p| name_eq(p, col)) {
                return Err(unsupported(format!(
                    "{col} is not a property of label {vlabel}, so GRAPH_TABLE cannot return it."
                )));
            }
            let e = format!("{}.{}", ident(dialect, &end_var), ident(dialect, col));
            if name_eq(col, &names[i]) {
                cols.push(e);
            } else {
                cols.push(format!("{e} AS {}", ident(dialect, &names[i])));
            }
        }
    }
    if cols.is_empty() {
        return Err(unsupported(
            "The final query uses none of the walked table's columns.",
        ));
    }

    // Pattern text: (start)<-[IS label]-{q}(end)
    let q = Quantifier {
        min: min_hops,
        max: max_hops,
        span: Span::default(),
    };
    let start_v = vertex_pattern(&start_var, &vlabel, start_where.join(" AND "));
    let end_v = vertex_pattern(&end_var, &vlabel, String::new());
    let edge = EdgePattern {
        filler: ElementFiller {
            label: Some(LabelSlot {
                syntax: LabelSyntax::Is,
                expr: Some(LabelExpr::Label(Ident::new(&elabel))),
                span: Span::default(),
            }),
            ..ElementFiller::default()
        },
        direction: if prev_is_dest {
            EdgeDirection::Left
        } else {
            EdgeDirection::Right
        },
        full: true,
        quantifier: Some(q),
        span: Span::default(),
    };
    let render = |els: Vec<PathElement>| {
        render_pattern(
            &GraphPattern {
                paths: vec![PathPattern {
                    variable: None,
                    search: None,
                    mode: None,
                    elements: els,
                    span: Span::default(),
                }],
                where_clause: None,
                span: Span::default(),
            },
            PatternSyntax::SqlPgq,
        )
        .text
    };
    let first = render(vec![PathElement::Vertex(start_v)]);
    let rest = render(vec![PathElement::Edge(edge), PathElement::Vertex(end_v)]);
    let graph_name = graph_sql_name(graph, dialect);
    let call = format!(
        "GRAPH_TABLE ({graph_name}\n  MATCH {first}\n        {rest}\n  COLUMNS ({}))",
        cols.join(", ")
    );

    // Splice into the final query.
    let mut alias_end = toks[ref_at].end;
    let mut alias = None;
    let mut k = ref_at + 1;
    if toks.get(k).is_some_and(|t| t.is_word("as")) {
        k += 1;
    }
    if let Some(t) = toks.get(k)
        && t.is_name()
        && !CLAUSE_WORDS.iter().any(|w| t.is_word(w))
        && !t.is_word("as")
    {
        alias = Some(t.value.clone());
        alias_end = t.end;
    }
    let qualified_use = toks[main.clone()].iter().enumerate().any(|(i, t)| {
        t.is_name()
            && name_eq(&t.value, &cte.name)
            && toks
                .get(with.main_at + i + 1)
                .is_some_and(|d| d.is_punct("."))
    });
    let alias_text = match (&alias, qualified_use) {
        (Some(a), _) => format!("{}{}", alias_kw(dialect), ident(dialect, a)),
        (None, true) => format!("{}{}", alias_kw(dialect), ident(dialect, &cte.name)),
        (None, false) => String::new(),
    };
    let main_start = toks[with.main_at].start;
    let mut main_text = String::new();
    main_text.push_str(&src[main_start..toks[ref_at].start]);
    main_text.push_str(&call);
    main_text.push_str(&alias_text);
    let tail = &src[alias_end..];
    let tail_trim = tail.trim_start_matches([' ', '\t']);
    let clause_next = ["where", "order", "group", "limit", "fetch", "offset"]
        .iter()
        .any(|w| {
            tail_trim.len() > w.len()
                && tail_trim.as_bytes()[..w.len()].eq_ignore_ascii_case(w.as_bytes())
                && !tail_trim.as_bytes()[w.len()].is_ascii_alphanumeric()
        });
    if clause_next && tail.len() != tail_trim.len() {
        main_text.push('\n');
        main_text.push_str(tail_trim);
    } else {
        main_text.push_str(tail);
    }
    // Put FROM on its own line when the final query was one line.
    let main_text = if !src[main_start..toks[ref_at].start].contains('\n') {
        main_text.replacen(" FROM GRAPH_TABLE", "\nFROM GRAPH_TABLE", 1)
    } else {
        main_text
    };
    // Other CTEs stay.
    let others: Vec<&CteDef> = with.ctes.iter().filter(|c2| !c2.recursive).collect();
    let mut body = String::new();
    if !others.is_empty() {
        let head_end = toks[with.with_at].end;
        body.push_str(&src[toks[with.with_at].start..head_end]);
        body.push(' ');
        let defs: Vec<String> = others
            .iter()
            .map(|c2| src[toks[c2.whole.start].start..toks[c2.whole.end - 1].end].to_string())
            .collect();
        body.push_str(&defs.join(",\n"));
        body.push('\n');
    }
    body.push_str(&main_text);

    let mut notes = Vec::new();
    if !dropped.is_empty() {
        let list = join_list(&dropped);
        notes.push(TranslateNote::info(
            "dropped",
            format!("{list} dropped (not used by the final query)."),
        ));
    }
    if !dropped_guards.is_empty() && max_hops.is_none() {
        notes.push(TranslateNote::warning(
            "unbounded_cycles",
            "The CTE guarded against cycles with no depth limit; the pattern's open-ended quantifier can repeat rows or run long on cyclic data. Add an upper bound.",
        ));
    } else if !dropped_guards.is_empty() {
        notes.push(TranslateNote::info(
            "cycle_guard_bounded",
            "The cycle guard is not needed: the bounded quantifier always stops. On data with cycles the pattern can return a row more than once where the CTE did not.",
        ));
    }
    if max_hops.is_none() {
        notes.push(TranslateNote::warning(
            "unbounded",
            "The CTE has no depth limit, so the pattern's quantifier has no upper bound.",
        ));
    }
    let mut out = String::new();
    out.push_str(&statement[..lead_end]);
    let header = match notes.iter().find(|n| n.key == "dropped") {
        Some(n) => format!("-- Rewritten from a recursive CTE by SQLly: {}", n.text),
        None => "-- Rewritten from a recursive CTE by SQLly.".to_string(),
    };
    out.push_str(&header);
    for n in notes
        .iter()
        .filter(|n| n.key != "dropped" && n.severity >= NoteSeverity::Info)
    {
        out.push('\n');
        out.push_str(&n.comment());
    }
    out.push('\n');
    out.push_str(body.trim_end());
    let lines_before = line_count(statement);
    let lines_after = line_count(&out);
    Ok(CteRewrite {
        sql: out,
        notes,
        graph: graph.qualified_name().display(),
        dropped,
        lines_before,
        lines_after,
    })
}

fn join_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => capitalize(one),
        [a, b] => capitalize(&format!("{a} and {b}")),
        _ => {
            let (last, rest) = items.split_last().unwrap_or((&items[0], &[]));
            capitalize(&format!("{}, and {last}", rest.join(", ")))
        }
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn rename_alias(
    src: &str,
    toks: &[SqlTok],
    r: &std::ops::Range<usize>,
    from: &str,
    to: &str,
) -> String {
    let mut out = String::new();
    let base = toks[r.start].start;
    let mut last = base;
    for k in r.clone() {
        let t = &toks[k];
        if t.is_name()
            && name_eq(&t.value, from)
            && toks.get(k + 1).is_some_and(|d| d.is_punct("."))
            && (k == 0 || !toks[k - 1].is_punct("."))
        {
            out.push_str(&src[last..t.start]);
            out.push_str(to);
            last = t.end;
        }
    }
    out.push_str(&src[last..toks[r.end - 1].end]);
    out
}

fn vertex_pattern(var: &str, label: &str, cond: String) -> VertexPattern {
    VertexPattern {
        filler: ElementFiller {
            variable: Some(Ident::new(var)),
            label: Some(LabelSlot {
                syntax: LabelSyntax::Is,
                expr: Some(LabelExpr::Label(Ident::new(label))),
                span: Span::default(),
            }),
            properties: Vec::new(),
            where_clause: (!cond.is_empty()).then(|| Snippet {
                text: cond,
                span: Span::default(),
            }),
            inner_span: Span::default(),
        },
        span: Span::default(),
    }
}

#[cfg(test)]
#[path = "cte_tests.rs"]
mod tests;
