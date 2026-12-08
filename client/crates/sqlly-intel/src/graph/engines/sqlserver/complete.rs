//! SQL Server graph completion (features 2 and 3).
//!
//! - Inside `MATCH(…)`: node positions offer the FROM aliases that are node
//!   tables, edge positions (`-(|`, `<-(|`) the aliases that are edge
//!   tables, ranked by whether the edge's `CONNECTION` constraint allows the
//!   neighbouring node tables (and in which direction). The start of a
//!   predicate also offers `SHORTEST_PATH(` and `LAST_NODE(`.
//! - `alias.` on a node or edge table offers its columns plus the
//!   pseudo-columns (`$node_id`; `$edge_id`, `$from_id`, `$to_id`). In the
//!   select list, a `FOR PATH` alias's columns come as the
//!   `STRING_AGG(…) WITHIN GROUP (GRAPH PATH)` aggregate SQL Server
//!   requires.
//! - DDL: node tables inside `CONNECTION (… TO …)`, `NODE`/`EDGE` after a
//!   `CREATE TABLE …` `AS`, and `$from_id`/`$to_id` in an edge table's
//!   `INSERT` column list.
//!
//! Items are the shared [`CompletionItem`] so IntelliSense can merge them
//! into its list.

use super::lex::{Tok, TokKind, lex};
use super::resolve::{GraphTableKind, table_kind};
use super::statement::{QueryBlock, block_at, query_blocks};
use crate::intellisense::{CompletionItem, CompletionKind, CompletionSource};
use sqlly_lang::graph::{EdgeTable, PropertyGraph, TableRef, VertexTable, name_eq};

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | b'#' | b'@') || c >= 0x80
}

/// Start of the identifier being typed at `caret`.
fn prefix_start(sql: &str, caret: usize) -> usize {
    let b = sql.as_bytes();
    let mut i = caret.min(b.len());
    while i > 0 && is_ident_byte(b[i - 1]) {
        i -= 1;
    }
    while i < caret && !sql.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn item(
    label: &str,
    insert: &str,
    kind: CompletionKind,
    score: i32,
    detail: String,
    span: (usize, usize),
) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        insert_text: insert.to_string(),
        kind,
        source: if matches!(kind, CompletionKind::Keyword | CompletionKind::Snippet) {
            CompletionSource::Keyword
        } else {
            CompletionSource::LiveMetadata
        },
        score,
        detail,
        replace_span: Some(span),
    }
}

/// Graph completions at `caret` (a byte offset). Empty when the caret is not
/// in a graph context.
pub fn complete(sql: &str, caret: usize, graph: &PropertyGraph) -> Vec<CompletionItem> {
    let caret = caret.min(sql.len());
    if !sql.is_char_boundary(caret) {
        return Vec::new();
    }
    let start = prefix_start(sql, caret);
    let typed = &sql[start..caret];
    let toks = lex(sql);
    // Significant tokens before the word being typed.
    let before: Vec<&Tok> = toks.iter().filter(|t| t.span.end <= start).collect();
    // Inside a string or comment: the lexer puts the caret inside a token.
    if toks
        .iter()
        .any(|t| t.span.start < caret && caret < t.span.end && t.kind != TokKind::Word)
    {
        return Vec::new();
    }
    let span = (start, caret);
    let mut out = Vec::new();
    let blocks = query_blocks(sql);
    // Trailing whitespace after the last token still belongs to its block.
    let probe = if typed.is_empty() {
        before.last().map_or(caret, |t| t.span.end)
    } else {
        caret
    };
    let block = block_at(&blocks, probe);

    // alias.
    if let (Some(dot), Some(q)) = (
        before.last(),
        before.len().checked_sub(2).map(|i| before[i]),
    ) && dot.is_punct(b'.')
        && dot.span.end == start
        && q.is_ident()
    {
        let alias = q.ident(sql);
        if let Some(b) = block {
            properties(sql, b, &alias, q.span.start, span, graph, &mut out);
        }
        // INSERT INTO dbo.edge ( handled below; a dotted table name is not
        // an alias.
        return filter(out, typed);
    }

    if let Some(b) = block
        && let Some(m) = b
            .matches
            .iter()
            .find(|m| m.body_span.start <= caret && (caret <= m.body_span.end || !m.closed))
    {
        let inside: Vec<&&Tok> = before
            .iter()
            .filter(|t| t.span.start >= m.body_span.start)
            .collect();
        match_position(sql, b, &inside, caret, span, graph, &mut out);
        return filter(out, typed);
    }

    ddl_positions(sql, &before, span, graph, &mut out);
    filter(out, typed)
}

fn filter(mut items: Vec<CompletionItem>, typed: &str) -> Vec<CompletionItem> {
    if !typed.is_empty() {
        let t = typed.to_ascii_lowercase();
        items.retain(|i| {
            i.label.to_ascii_lowercase().starts_with(&t)
                || i.label.to_ascii_lowercase().contains(&t)
        });
        for i in &mut items {
            if i.label.to_ascii_lowercase().starts_with(&t) {
                i.score += 50;
            }
        }
    }
    items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
    items.dedup_by(|a, b| a.label == b.label);
    items
}

fn kind_label(k: GraphTableKind<'_>) -> &'static str {
    match k {
        GraphTableKind::Node(_) => "node table",
        GraphTableKind::Edge(_) => "edge table",
        GraphTableKind::Other => "table",
    }
}

fn properties(
    sql: &str,
    block: &QueryBlock,
    alias: &str,
    alias_start: usize,
    span: (usize, usize),
    graph: &PropertyGraph,
    out: &mut Vec<CompletionItem>,
) {
    let Some(it) = block.item(alias) else { return };
    let kind = table_kind(graph, &it.table);
    let (columns, pseudo): (Vec<(String, Option<String>)>, &[&str]) = match kind {
        GraphTableKind::Node(v) => (cols_of(&v.labels), &["$node_id"]),
        GraphTableKind::Edge(e) => (cols_of(&e.labels), &["$edge_id", "$from_id", "$to_id"]),
        GraphTableKind::Other => return,
    };
    let table = it.table.display();
    let in_select = block.select_span.start <= span.0
        && span.0 <= block.select_span.end.max(block.select_span.start);
    if it.for_path.is_some() && in_select {
        // FOR PATH columns must be aggregated; replace `alias.` too.
        let whole = (alias_start, span.1);
        for (c, ty) in &columns {
            let agg = if ty.as_deref().is_some_and(|t| t.contains("char"))
                || c.eq_ignore_ascii_case("name")
            {
                format!(
                    "STRING_AGG({alias}.{c}, '->') WITHIN GROUP (GRAPH PATH) AS {alias}_{c}_path"
                )
            } else {
                format!(
                    "STRING_AGG(CAST({alias}.{c} AS nvarchar(max)), '->') WITHIN GROUP (GRAPH PATH) AS {alias}_{c}_path"
                )
            };
            out.push(item(
                c,
                &agg,
                CompletionKind::Snippet,
                900,
                format!("{table} · FOR PATH, aggregated along the path"),
                whole,
            ));
            out.push(item(
                &format!("{c} (last)"),
                &format!("LAST_VALUE({alias}.{c}) WITHIN GROUP (GRAPH PATH) AS {alias}_{c}_last"),
                CompletionKind::Snippet,
                850,
                format!("{table} · last node's value"),
                whole,
            ));
        }
        out.push(item(
            "COUNT (hops)",
            &format!("COUNT({alias}.$node_id) WITHIN GROUP (GRAPH PATH) AS hops"),
            CompletionKind::Snippet,
            800,
            "path length".to_string(),
            whole,
        ));
        let _ = sql;
        return;
    }
    for (c, ty) in columns {
        out.push(item(
            &c,
            &c,
            CompletionKind::Column,
            900,
            format!("{table} · {}", ty.unwrap_or_default()),
            span,
        ));
    }
    for p in pseudo {
        out.push(item(
            p,
            p,
            CompletionKind::Column,
            800,
            format!("{table} · {} pseudo-column", kind_label(kind)),
            span,
        ));
    }
}

fn cols_of(labels: &[sqlly_lang::graph::LabelDef]) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for p in labels.iter().flat_map(|l| &l.properties) {
        if !out.iter().any(|(n, _)| name_eq(n, &p.name)) {
            out.push((p.name.clone(), p.data_type.clone()));
        }
    }
    out
}

fn vertex_of<'g>(
    graph: &'g PropertyGraph,
    block: &QueryBlock,
    name: &str,
) -> Option<&'g VertexTable> {
    match table_kind(graph, &block.item(name)?.table) {
        GraphTableKind::Node(v) => Some(v),
        _ => None,
    }
}

fn edge_of<'g>(graph: &'g PropertyGraph, block: &QueryBlock, name: &str) -> Option<&'g EdgeTable> {
    match table_kind(graph, &block.item(name)?.table) {
        GraphTableKind::Edge(e) => Some(e),
        _ => None,
    }
}

fn allows(e: &EdgeTable, from: Option<&VertexTable>, to: Option<&VertexTable>) -> bool {
    e.is_unconstrained()
        || e.connections.iter().any(|c| {
            from.is_none_or(|f| name_eq(&c.source.vertex, &f.alias))
                && to.is_none_or(|t| name_eq(&c.destination.vertex, &t.alias))
        })
}

#[derive(Debug, PartialEq)]
enum Pos {
    /// Edge name after `-(` (outgoing from `left`) or `<-(` (incoming).
    Edge {
        left: Option<String>,
        incoming: bool,
    },
    /// Node name; `after_edge` = (edge alias, left node, incoming).
    Node {
        after_edge: Option<(String, Option<String>, bool)>,
        predicate_start: bool,
    },
}

fn match_position(
    sql: &str,
    block: &QueryBlock,
    inside: &[&&Tok],
    caret: usize,
    span: (usize, usize),
    graph: &PropertyGraph,
    out: &mut Vec<CompletionItem>,
) {
    let n = inside.len();
    let w = |i: usize| inside.get(i).map(|t| ***t);
    let last = n.checked_sub(1).and_then(w);
    let last2 = n.checked_sub(2).and_then(w);
    let last3 = n.checked_sub(3).and_then(w);
    let ident_text = |t: Option<Tok>| t.filter(Tok::is_ident).map(|t| t.ident(sql));
    let pos = match (last3, last2, last) {
        // `x -(` | `x <-(`
        (_, Some(a), Some(b)) if a.is_punct(b'-') && b.is_punct(b'(') => {
            let lt = n.checked_sub(3).and_then(w);
            let incoming = lt.is_some_and(|t| t.is_punct(b'<'));
            let node_idx = if incoming {
                n.checked_sub(4)
            } else {
                n.checked_sub(3)
            };
            Pos::Edge {
                left: node_idx.and_then(w).and_then(|t| ident_text(Some(t))),
                incoming,
            }
        }
        // `)->` or `)-` after an edge.
        (_, Some(a), Some(b)) if a.is_punct(b'-') && b.is_punct(b'>') => {
            after_edge(sql, inside, n - 2, false)
        }
        (_, Some(a), Some(b)) if a.is_punct(b')') && b.is_punct(b'-') => {
            after_edge(sql, inside, n - 1, true)
        }
        _ => {
            let predicate_start = last.is_none() || last.is_some_and(|t| t.is_word(sql, "and"));
            let in_call = last.is_some_and(|t| t.is_punct(b'('))
                && last2.is_some_and(|t| {
                    t.is_word(sql, "shortest_path") || t.is_word(sql, "last_node")
                });
            if predicate_start || in_call {
                Pos::Node {
                    after_edge: None,
                    predicate_start,
                }
            } else {
                return;
            }
        }
    };
    let _ = caret;
    match pos {
        Pos::Edge { left, incoming } => {
            let left_v = left.as_deref().and_then(|l| vertex_of(graph, block, l));
            for it in &block.from {
                let GraphTableKind::Edge(e) = table_kind(graph, &it.table) else {
                    continue;
                };
                let ok = if incoming {
                    allows(e, None, left_v)
                } else {
                    allows(e, left_v, None)
                };
                let reverse = if incoming {
                    allows(e, left_v, None)
                } else {
                    allows(e, None, left_v)
                };
                let (score, detail) = match (ok, reverse) {
                    (true, _) => (1000, format!("edge · {}", connections_text(e))),
                    (false, true) => (
                        400,
                        format!("edge · other direction: {}", connections_text(e)),
                    ),
                    _ => (
                        100,
                        format!(
                            "edge · cannot touch {}",
                            left_v.map_or("?".into(), |v| v.table.display())
                        ),
                    ),
                };
                out.push(item(
                    it.name(),
                    it.name(),
                    CompletionKind::Table,
                    score,
                    detail,
                    span,
                ));
            }
        }
        Pos::Node {
            after_edge,
            predicate_start,
        } => {
            let constraint = after_edge.as_ref().and_then(|(e, left, incoming)| {
                let e = edge_of(graph, block, e)?;
                let l = left.as_deref().and_then(|l| vertex_of(graph, block, l));
                Some((e, l, *incoming))
            });
            for it in &block.from {
                let GraphTableKind::Node(v) = table_kind(graph, &it.table) else {
                    continue;
                };
                let (score, detail) = match constraint {
                    Some((e, l, incoming)) => {
                        let ok = if incoming {
                            allows(e, Some(v), l)
                        } else {
                            allows(e, l, Some(v))
                        };
                        if ok {
                            (1000, format!("node · {}", v.table.display()))
                        } else {
                            (
                                100,
                                format!(
                                    "node · {} cannot be reached over {}",
                                    v.table.display(),
                                    e.table.display()
                                ),
                            )
                        }
                    }
                    None => (900, format!("node · {}", v.table.display())),
                };
                out.push(item(
                    it.name(),
                    it.name(),
                    CompletionKind::Table,
                    score,
                    detail,
                    span,
                ));
            }
            if predicate_start {
                out.push(item(
                    "SHORTEST_PATH",
                    "SHORTEST_PATH(",
                    CompletionKind::Keyword,
                    500,
                    "arbitrary-length path".into(),
                    span,
                ));
                out.push(item(
                    "LAST_NODE",
                    "LAST_NODE(",
                    CompletionKind::Keyword,
                    450,
                    "chain from the end of a SHORTEST_PATH".into(),
                    span,
                ));
            }
        }
    }
}

/// Node position after an edge: `inside[close]` is the `)` closing the edge.
fn after_edge(sql: &str, inside: &[&&Tok], dash_idx: usize, incoming_close: bool) -> Pos {
    // ... a -( e ) - >   or   a <-( e ) -
    let get = |i: usize| inside.get(i).map(|t| ***t);
    let close_idx = dash_idx.checked_sub(1);
    let edge = close_idx
        .and_then(|c| c.checked_sub(1))
        .and_then(get)
        .filter(Tok::is_ident);
    let open_idx = close_idx.and_then(|c| c.checked_sub(2));
    let lt = open_idx
        .and_then(|o| o.checked_sub(2))
        .and_then(get)
        .is_some_and(|t| t.is_punct(b'<'));
    let left_idx = open_idx.and_then(|o| o.checked_sub(if lt { 3 } else { 2 }));
    let left = left_idx
        .and_then(get)
        .filter(Tok::is_ident)
        .map(|t| t.ident(sql));
    Pos::Node {
        after_edge: edge.map(|e| (e.ident(sql), left, incoming_close)),
        predicate_start: false,
    }
}

fn connections_text(e: &EdgeTable) -> String {
    if e.is_unconstrained() {
        return "any node to any node".into();
    }
    e.connections
        .iter()
        .map(|c| format!("{} → {}", c.source.vertex, c.destination.vertex))
        .collect::<Vec<_>>()
        .join(", ")
}

fn ddl_positions(
    sql: &str,
    before: &[&Tok],
    span: (usize, usize),
    graph: &PropertyGraph,
    out: &mut Vec<CompletionItem>,
) {
    let last = before.last().copied();
    let last2 = before.len().checked_sub(2).map(|i| before[i]);
    // CONNECTION ( | , TO
    let in_connection = {
        let mut depth_open = None;
        for (i, t) in before.iter().enumerate().rev() {
            if t.is_punct(b')') {
                break;
            }
            if t.is_punct(b'(') {
                depth_open = Some(i);
                break;
            }
        }
        depth_open.is_some_and(|i| i > 0 && before[i - 1].is_word(sql, "connection"))
    };
    if in_connection
        && last.is_some_and(|t| t.is_punct(b'(') || t.is_punct(b',') || t.is_word(sql, "to"))
    {
        for v in &graph.vertex_tables {
            let name = v.table.display();
            out.push(item(
                &name,
                &name,
                CompletionKind::Table,
                900,
                "node table".into(),
                span,
            ));
        }
        return;
    }
    // CREATE TABLE x (…) AS |
    if last.is_some_and(|t| t.is_word(sql, "as"))
        && last2.is_some_and(|t| t.is_punct(b')') || t.is_ident())
    {
        let is_create = before
            .iter()
            .rev()
            .take(400)
            .any(|t| t.is_word(sql, "table"))
            && before
                .iter()
                .rev()
                .take(400)
                .any(|t| t.is_word(sql, "create"));
        let after_columns = last2.is_some_and(|t| t.is_punct(b')') && t.depth == 0);
        if is_create && after_columns {
            out.push(item(
                "NODE",
                "NODE",
                CompletionKind::Keyword,
                900,
                "graph node table".into(),
                span,
            ));
            out.push(item(
                "EDGE",
                "EDGE",
                CompletionKind::Keyword,
                890,
                "graph edge table".into(),
                span,
            ));
        }
        return;
    }
    // INSERT [INTO] edge ( |, …
    let mut i = before.len();
    let mut open = None;
    while i > 0 {
        i -= 1;
        let t = before[i];
        if t.is_punct(b')') {
            return;
        }
        if t.is_punct(b'(') {
            open = Some(i);
            break;
        }
        if !(t.is_ident() || t.is_punct(b',')) {
            return;
        }
    }
    let Some(o) = open else { return };
    // Walk back over the table name.
    let mut j = o;
    let mut parts = Vec::new();
    while j > 0 && before[j - 1].is_ident() {
        parts.push(before[j - 1].ident(sql));
        j -= 1;
        if j > 0 && before[j - 1].is_punct(b'.') {
            j -= 1;
        } else {
            break;
        }
    }
    let kw = j.checked_sub(1).map(|k| before[k]);
    let kw2 = j.checked_sub(2).map(|k| before[k]);
    let is_insert = kw.is_some_and(|t| t.is_word(sql, "insert"))
        || (kw.is_some_and(|t| t.is_word(sql, "into"))
            && kw2.is_some_and(|t| t.is_word(sql, "insert")));
    if !is_insert || parts.is_empty() {
        return;
    }
    parts.reverse();
    let name = parts.pop().unwrap_or_default();
    let schema = parts.pop();
    let table = TableRef::new(schema.as_deref(), &name);
    if let GraphTableKind::Edge(e) = table_kind(graph, &table) {
        out.push(item(
            "$from_id",
            "$from_id",
            CompletionKind::Column,
            1000,
            "edge source ($node_id of the from node)".into(),
            span,
        ));
        out.push(item(
            "$to_id",
            "$to_id",
            CompletionKind::Column,
            990,
            "edge target ($node_id of the to node)".into(),
            span,
        ));
        for (c, ty) in cols_of(&e.labels) {
            out.push(item(
                &c,
                &c,
                CompletionKind::Column,
                800,
                ty.unwrap_or_default(),
                span,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::engines::sqlserver::fixture::demo_graph;

    /// Complete at the `|` marker.
    fn at(sql_with_caret: &str) -> Vec<(String, i32)> {
        let caret = sql_with_caret.find('|').unwrap();
        let sql = sql_with_caret.replacen('|', "", 1);
        complete(&sql, caret, &demo_graph())
            .into_iter()
            .map(|i| (i.label, i.score))
            .collect()
    }

    fn labels(sql: &str) -> Vec<String> {
        at(sql).into_iter().map(|(l, _)| l).collect()
    }

    const FROM: &str =
        "FROM Person p1, friendOf f, livesIn l, worksAt w, Person p2, City c, Company co";

    #[test]
    fn edge_position_ranks_edges_the_constraint_allows() {
        let got = at(&format!("SELECT 1 {FROM} WHERE MATCH(c-(|"));
        // From a City, nothing leaves: livesIn/locatedIn arrive.
        assert!(got.iter().all(|(_, s)| *s < 1000), "{got:?}");
        let l = got.iter().find(|(n, _)| n == "l").unwrap();
        assert_eq!(l.1, 400, "livesIn works the other way round");
        let got = at(&format!("SELECT 1 {FROM} WHERE MATCH(p1-(|"));
        let names: Vec<&str> = got
            .iter()
            .filter(|(_, s)| *s >= 1000)
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(names, vec!["f", "l", "w"]);
        let got = at(&format!("SELECT 1 {FROM} WHERE MATCH(c<-(|"));
        let top: Vec<&str> = got
            .iter()
            .filter(|(_, s)| *s >= 1000)
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(top, vec!["l"]);
    }

    #[test]
    fn node_position_after_an_edge_ranks_reachable_nodes() {
        let got = at(&format!("SELECT 1 {FROM} WHERE MATCH(p1-(l)->|"));
        assert_eq!(got[0].0, "c");
        assert!(got.iter().find(|(n, _)| n == "p2").unwrap().1 < 1000);
        let got = at(&format!("SELECT 1 {FROM} WHERE MATCH(c<-(l)-|"));
        assert_eq!(
            got.iter()
                .filter(|(_, s)| *s >= 1000)
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>(),
            vec!["p1", "p2"]
        );
    }

    #[test]
    fn predicate_start_offers_nodes_and_keywords() {
        let got = labels(&format!("SELECT 1 {FROM} WHERE MATCH(p1-(f)->p2 AND |"));
        for want in ["p1", "p2", "c", "co", "SHORTEST_PATH", "LAST_NODE"] {
            assert!(got.contains(&want.to_string()), "{want} in {got:?}");
        }
        assert!(!got.contains(&"f".to_string()), "edges are not nodes");
        let got = labels(&format!("SELECT 1 {FROM} WHERE MATCH(SHO|"));
        assert_eq!(got[0], "SHORTEST_PATH");
    }

    #[test]
    fn property_completion_with_pseudo_columns() {
        let got = labels(&format!("SELECT p1.| {FROM} WHERE MATCH(p1-(f)->p2)"));
        assert_eq!(got, vec!["age", "id", "name", "$node_id"]);
        let got = labels(&format!("SELECT f.| {FROM} WHERE MATCH(p1-(f)->p2)"));
        assert_eq!(got, vec!["since", "$edge_id", "$from_id", "$to_id"]);
        let got = labels(&format!("SELECT p1.na| {FROM}"));
        assert_eq!(got, vec!["name"]);
    }

    #[test]
    fn for_path_columns_become_aggregates() {
        let sql = "SELECT p1.name, p2.| FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+))";
        let caret = sql.find('|').unwrap();
        let clean = sql.replacen('|', "", 1);
        let items = complete(&clean, caret, &demo_graph());
        let name = items.iter().find(|i| i.label == "name").unwrap();
        assert_eq!(
            name.insert_text,
            "STRING_AGG(p2.name, '->') WITHIN GROUP (GRAPH PATH) AS p2_name_path"
        );
        let (a, b) = name.replace_span.unwrap();
        assert_eq!(&clean[a..b], "p2.");
        assert!(items.iter().any(|i| i.label == "COUNT (hops)"));
    }

    #[test]
    fn ddl_contexts() {
        let got = labels("CREATE TABLE likes (CONSTRAINT EC CONNECTION (dbo.Person TO |");
        assert_eq!(got, vec!["dbo.City", "dbo.Company", "dbo.Person"]);
        let got = labels("CREATE TABLE Food (id int) AS |");
        assert_eq!(got, vec!["NODE", "EDGE"]);
        let got = labels("INSERT INTO dbo.friendOf (|");
        assert_eq!(got, vec!["$from_id", "$to_id", "since"]);
        let got = labels("INSERT dbo.friendOf ($from_id, |");
        assert!(got.contains(&"$to_id".to_string()));
        assert!(labels("INSERT INTO dbo.Person (|").is_empty());
    }

    #[test]
    fn nothing_outside_graph_contexts_or_in_strings() {
        assert!(labels("SELECT | FROM Person").is_empty());
        assert!(labels("SELECT 'p1.|' FROM Person p1").is_empty());
    }

    #[test]
    fn every_caret_is_safe() {
        let sql = format!(
            "SELECT p1.name, p2.$node_id {FROM} WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2){{1,3}}) AND LAST_NODE(p2)<-(l)-c); CREATE TABLE e (CONSTRAINT x CONNECTION (A TO B)) AS EDGE; INSERT e ($from_id"
        );
        let g = demo_graph();
        for c in 0..=sql.len() {
            let _ = complete(&sql, c, &g);
        }
    }
}
