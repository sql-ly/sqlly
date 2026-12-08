//! Cypher completion inside FalkorDB command lines (features 1, 2, 3 for
//! FalkorDB): graph names in the key slot of `GRAPH.QUERY`, and inside the
//! quoted query node labels after `(a:`, relationship types after `[:`
//! (those seen leaving the adjacent node's label first), properties after
//! `a.` and in `{…}` maps of a labelled element, the `db.*` procedures,
//! and Cypher keywords, functions and the query's own variables elsewhere.
//!
//! Like the rest of Redis IntelliSense it looks at the caret's line only.
//! The graphs come from the schema the explorer sampled
//! ([`super::FalkorDbGraph`]'s catalog queries).

use super::quote_label;
use crate::intellisense::{CompletionItem, CompletionKind, CompletionSource, EXACT_LABEL_BOOST};
use sqlly_lang::graph::keywords::{graph_functions, graph_keywords};
use sqlly_lang::graph::locate::parse_falkor_command;
use sqlly_lang::graph::{GraphDialect, PropertyGraph, name_eq};

/// The popup for a caret on a `GRAPH.*` line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CypherCompletion {
    pub items: Vec<CompletionItem>,
    /// Absolute offset the accepted item replaces from.
    pub replace_start: usize,
    pub reason: String,
}

/// FalkorDB's built-in procedures (`CALL db.labels()`).
pub const PROCEDURES: &[(&str, &str)] = &[
    ("labels()", "node labels in the graph"),
    ("relationshipTypes()", "relationship types in the graph"),
    ("propertyKeys()", "property keys in the graph"),
    ("indexes()", "indexes in the graph"),
    ("constraints()", "constraints in the graph"),
    ("meta.stats()", "node, relationship and label counts"),
    (
        "idx.fulltext.queryNodes(",
        "full-text query over a node index",
    ),
    (
        "idx.vector.queryNodes(",
        "vector similarity over a node index",
    ),
    ("algo.BFS(", "breadth-first traversal"),
    ("algo.pageRank(", "PageRank scores"),
];

const LABEL_SCORE: i32 = 120;
const PREFERRED_TYPE_SCORE: i32 = 130;
const NAME_SCORE: i32 = 110;
const VARIABLE_SCORE: i32 = 105;
const KEYWORD_SCORE: i32 = 90;
const FUNCTION_SCORE: i32 = 85;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bracket {
    Paren,
    Square,
    Brace,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn starts_with_ci(label: &str, prefix: &str) -> bool {
    let label = label.trim_start_matches('`');
    let prefix = prefix.trim_start_matches('`');
    label.len() >= prefix.len()
        && label
            .bytes()
            .zip(prefix.bytes())
            .all(|(a, b)| a.eq_ignore_ascii_case(&b))
}

struct Scan {
    stack: Vec<(Bracket, usize)>,
    /// The caret sits inside a string literal or comment.
    opaque: bool,
}

/// Bracket stack (with each bracket's offset) at the end of `body`,
/// skipping strings and comments.
fn scan(body: &str) -> Scan {
    let b = body.as_bytes();
    let mut stack = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            match body[i..].find('\n') {
                Some(p) => i += p + 1,
                None => {
                    return Scan {
                        stack,
                        opaque: true,
                    };
                }
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            match body[i + 2..].find("*/") {
                Some(p) => i += p + 4,
                None => {
                    return Scan {
                        stack,
                        opaque: true,
                    };
                }
            }
            continue;
        }
        let escaped_double = c == b'\\' && b.get(i + 1) == Some(&b'"');
        if c == b'\'' || escaped_double {
            i += if escaped_double { 2 } else { 1 };
            let mut closed = false;
            while i < b.len() {
                if escaped_double && b[i] == b'\\' && b.get(i + 1) == Some(&b'"') {
                    i += 2;
                    closed = true;
                    break;
                }
                if !escaped_double && b[i] == b'\'' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            if !closed {
                return Scan {
                    stack,
                    opaque: true,
                };
            }
            continue;
        }
        match c {
            b'(' => stack.push((Bracket::Paren, i)),
            b'[' => stack.push((Bracket::Square, i)),
            b'{' => stack.push((Bracket::Brace, i)),
            b')' | b']' | b'}' => {
                stack.pop();
            }
            b'\\' => i += 1,
            _ => {}
        }
        i += 1;
    }
    Scan {
        stack,
        opaque: false,
    }
}

/// `(var:Label` / `[var:TYPE` declarations in `text`, in order; with
/// `nodes_only`, node labels alone.
fn declared_labels(text: &str, nodes_only: bool) -> Vec<(String, String)> {
    use super::cypher::CypherTokenKind as K;
    let mut out = Vec::new();
    for t in super::cypher::cypher_tokens(text) {
        if t.kind == K::Label || (!nodes_only && t.kind == K::RelType) {
            // The variable is the word right before the first `:` of this
            // element, if any.
            let before = &text[..t.start];
            let open = before.rfind(['(', '[']).unwrap_or(0);
            let inner = before[open..].trim_start_matches(['(', '[']);
            let var: String = inner
                .bytes()
                .take_while(|b| is_word(*b))
                .map(char::from)
                .collect();
            let label = text[t.start..t.end].trim_matches('`').to_string();
            if !var.is_empty() {
                out.push((var, label));
            } else {
                out.push((String::new(), label));
            }
        }
    }
    out
}

/// Variables bound in `text` (pattern variables, `AS` aliases, `UNWIND … AS`).
fn declared_variables(text: &str) -> Vec<String> {
    use super::cypher::CypherTokenKind as K;
    let toks = super::cypher::cypher_tokens(text);
    let mut out: Vec<String> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.kind != K::Variable {
            continue;
        }
        let word = &text[t.start..t.end];
        let prev_byte = text[..t.start].trim_end().bytes().last();
        let after_as = i > 0
            && toks[i - 1].kind == K::Keyword
            && text[toks[i - 1].start..toks[i - 1].end].eq_ignore_ascii_case("as");
        if (matches!(prev_byte, Some(b'(' | b'[')) || after_as || is_path_var(text, t.end))
            && !out.iter().any(|v| v == word)
        {
            out.push(word.to_string());
        }
    }
    out
}

/// `p = (…)`.
fn is_path_var(text: &str, end: usize) -> bool {
    let rest = text[end..].trim_start();
    rest.starts_with('=') && rest[1..].trim_start().starts_with('(')
}

fn item(
    label: &str,
    insert: String,
    kind: CompletionKind,
    score: i32,
    detail: String,
    span: (usize, usize),
    prefix: &str,
) -> CompletionItem {
    let mut score = score;
    if label.eq_ignore_ascii_case(prefix.trim_start_matches('`')) {
        score += EXACT_LABEL_BOOST;
    }
    CompletionItem {
        label: label.to_string(),
        insert_text: insert,
        kind,
        source: CompletionSource::LiveMetadata,
        score,
        detail,
        replace_span: Some(span),
    }
}

/// Complete at `cursor` when the caret's line is a `GRAPH.*` command and
/// the caret is in its graph-name slot or inside its quoted query. `None`
/// hands the caret back to Redis command completion (command names,
/// options after the query).
pub fn complete_falkor(
    text: &str,
    cursor: usize,
    graphs: &[PropertyGraph],
) -> Option<CypherCompletion> {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let line_start = text[..cursor].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let line_end = text[cursor..]
        .find('\n')
        .map(|p| cursor + p)
        .unwrap_or(text.len());
    let line = &text[line_start..line_end];
    let caret = cursor - line_start;
    let cmd = parse_falkor_command(line)?;
    let cmd_end = line.len() - line.trim_start().len() + cmd.command.len();
    if caret <= cmd_end {
        return None;
    }

    // Graph-name slot.
    let in_name = match &cmd.graph_name {
        Some((_, span)) => caret >= span.start && caret <= span.end,
        None => line[cmd_end..caret].trim().is_empty(),
    };
    if in_name {
        if graphs.is_empty() || cmd.command == "GRAPH.LIST" {
            return None;
        }
        let start = match &cmd.graph_name {
            Some((_, span)) => span.start,
            None => caret,
        };
        let prefix = &line[start..caret];
        let span = (line_start + start, cursor);
        let mut out = CypherCompletion {
            replace_start: line_start + start,
            reason: "graph names".into(),
            ..Default::default()
        };
        for g in graphs {
            if starts_with_ci(&g.name, prefix) {
                out.items.push(item(
                    &g.name,
                    crate::query::safety::redis::quote_argument(g.name.as_bytes()),
                    CompletionKind::Database,
                    NAME_SCORE,
                    format!(
                        "graph · {} labels · {} relationship types",
                        g.vertex_labels().len(),
                        g.edge_labels().len()
                    ),
                    span,
                    prefix,
                ));
            }
        }
        finish(&mut out);
        return Some(out);
    }

    let q = cmd.query_span?;
    if caret < q.start || caret > q.end {
        return None;
    }
    let body = &line[q.start..caret];
    let graph = cmd
        .graph_name
        .as_ref()
        .and_then(|(name, _)| graphs.iter().find(|g| name_eq(&g.name, name)));
    Some(complete_body(
        &line[q.start..q.end],
        body,
        line_start + q.start,
        graph,
    ))
}

/// Complete inside a Cypher query. `body` ends at the caret; `whole` is the
/// whole query (variables declared after the caret still count); `base` is
/// the absolute offset of the query's first byte.
pub fn complete_body(
    whole: &str,
    body: &str,
    base: usize,
    graph: Option<&PropertyGraph>,
) -> CypherCompletion {
    let b = body.as_bytes();
    let mut start = body.len();
    while start > 0 && (is_word(b[start - 1]) || b[start - 1] == b'`') {
        start -= 1;
    }
    let prefix = &body[start..];
    let span = (base + start, base + body.len());
    let mut out = CypherCompletion {
        replace_start: base + start,
        ..Default::default()
    };
    let state = scan(&body[..start]);
    if state.opaque {
        out.reason = "inside a string or comment".into();
        return out;
    }
    let before = body[..start].trim_end();
    let prev = before.bytes().last();
    let top = state.stack.last().copied();

    // `:` / `|` in a pattern: labels in ( ), relationship types in [ ].
    let label_slot = match (prev, top) {
        (Some(b':'), Some((Bracket::Paren | Bracket::Square, _))) => true,
        (Some(b'|'), Some((Bracket::Square, _))) => {
            // Only when the `|` continues a type list (`[:A|`).
            let open = top.map(|t| t.1).unwrap_or(0);
            body[open..start].contains(':')
        }
        _ => false,
    };
    if label_slot {
        let Some(g) = graph else {
            out.reason = "unknown graph: no labels to offer".into();
            return out;
        };
        let (bracket, open) = top.expect("label slot has a bracket");
        if bracket == Bracket::Paren {
            for label in g.vertex_labels() {
                if starts_with_ci(label, prefix) {
                    out.items.push(item(
                        label,
                        quote_label(label),
                        CompletionKind::Table,
                        LABEL_SCORE,
                        "node label".into(),
                        span,
                        prefix,
                    ));
                }
            }
            out.reason = format!("node labels of {}", g.name);
        } else {
            // The node before the edge: `(a:Person)-[:|`.
            let node_open = body[..open].rfind('(').unwrap_or(0);
            let source = declared_labels(&body[node_open..open], true)
                .last()
                .map(|(_, l)| l.clone());
            let preferred: Vec<&str> = match &source {
                Some(s) => g.edge_labels_between(Some(s), None),
                None => Vec::new(),
            };
            for t in g.edge_labels() {
                if starts_with_ci(t, prefix) {
                    let seen = preferred.iter().any(|p| name_eq(p, t));
                    let detail = match (&source, seen) {
                        (Some(s), true) => format!("relationship type from {s}"),
                        _ => "relationship type".to_string(),
                    };
                    out.items.push(item(
                        t,
                        quote_label(t),
                        CompletionKind::Type,
                        if seen {
                            PREFERRED_TYPE_SCORE
                        } else {
                            LABEL_SCORE
                        },
                        detail,
                        span,
                        prefix,
                    ));
                }
            }
            out.reason = format!("relationship types of {}", g.name);
        }
        finish(&mut out);
        return out;
    }

    // `var.` → properties; `db.` → procedures.
    if body[..start].ends_with('.') {
        let owner_end = before.len() - 1;
        let ob = before.as_bytes();
        let mut owner_start = owner_end;
        while owner_start > 0 && is_word(ob[owner_start - 1]) {
            owner_start -= 1;
        }
        let owner = &before[owner_start..owner_end];
        if owner.eq_ignore_ascii_case("db") {
            for (name, detail) in PROCEDURES {
                if starts_with_ci(name, prefix) {
                    let label = name.trim_end_matches(['(', ')']);
                    out.items.push(item(
                        label,
                        name.to_string(),
                        CompletionKind::Procedure,
                        FUNCTION_SCORE,
                        detail.to_string(),
                        span,
                        prefix,
                    ));
                }
            }
            out.reason = "FalkorDB procedures".into();
            finish(&mut out);
            return out;
        }
        if let Some(g) = graph {
            let labels: Vec<String> = declared_labels(whole, false)
                .into_iter()
                .filter(|(v, _)| name_eq(v, owner))
                .map(|(_, l)| l)
                .collect();
            push_properties(&mut out, g, &labels, prefix, span);
            out.reason = if labels.is_empty() {
                format!("properties of {} (any label)", g.name)
            } else {
                format!("properties of {}", labels.join(", "))
            };
        }
        finish(&mut out);
        return out;
    }

    // Map keys of a labelled element: `(a:Person {` / `, `.
    if let Some((Bracket::Brace, open)) = top
        && matches!(prev, Some(b'{' | b','))
        && let Some(g) = graph
    {
        let element_open = state
            .stack
            .iter()
            .rev()
            .skip(1)
            .find(|(k, _)| matches!(k, Bracket::Paren | Bracket::Square))
            .map(|(_, o)| *o);
        if let Some(eo) = element_open {
            let labels: Vec<String> = declared_labels(&body[eo..open], false)
                .into_iter()
                .map(|(_, l)| l)
                .collect();
            push_properties(&mut out, g, &labels, prefix, span);
            out.reason = "property keys".into();
            finish(&mut out);
            return out;
        }
    }

    // Anywhere else: variables, keywords, functions. An empty prefix after
    // an operator stays quiet unless the caller asked (the editor decides).
    for v in declared_variables(whole) {
        if starts_with_ci(&v, prefix) && v != prefix {
            out.items.push(item(
                &v,
                v.clone(),
                CompletionKind::Parameter,
                VARIABLE_SCORE,
                "variable".into(),
                span,
                prefix,
            ));
        }
    }
    if !prefix.is_empty() {
        for k in graph_keywords(GraphDialect::FalkorDb) {
            if starts_with_ci(k, prefix) {
                let upper = k.to_ascii_uppercase();
                out.items.push(item(
                    &upper,
                    upper.clone(),
                    CompletionKind::Keyword,
                    KEYWORD_SCORE,
                    "Cypher keyword".into(),
                    span,
                    prefix,
                ));
            }
        }
        for f in graph_functions(GraphDialect::FalkorDb) {
            if starts_with_ci(f, prefix) {
                out.items.push(item(
                    f,
                    format!("{f}("),
                    CompletionKind::Function,
                    FUNCTION_SCORE,
                    "Cypher function".into(),
                    span,
                    prefix,
                ));
            }
        }
    }
    out.reason = "Cypher keywords, functions and variables".into();
    finish(&mut out);
    out
}

fn push_properties(
    out: &mut CypherCompletion,
    g: &PropertyGraph,
    labels: &[String],
    prefix: &str,
    span: (usize, usize),
) {
    let mut seen: Vec<String> = Vec::new();
    let mut add = |name: &str, detail: String, out: &mut CypherCompletion| {
        if starts_with_ci(name, prefix) && !seen.iter().any(|s| s == name) {
            seen.push(name.to_string());
            out.items.push(item(
                name,
                quote_label(name),
                CompletionKind::Column,
                LABEL_SCORE,
                detail,
                span,
                prefix,
            ));
        }
    };
    if labels.is_empty() {
        let all = g
            .vertex_tables
            .iter()
            .flat_map(|v| v.labels.iter())
            .chain(g.edge_tables.iter().flat_map(|e| e.labels.iter()));
        for l in all {
            for p in &l.properties {
                add(&p.name, property_detail(&l.name, p), out);
            }
        }
    } else {
        for l in labels {
            for p in g.properties_of_label(l) {
                add(&p.name, property_detail(l, p), out);
            }
        }
    }
}

fn property_detail(label: &str, p: &sqlly_lang::graph::PropertyDef) -> String {
    match &p.data_type {
        Some(t) => format!("{label} · {t}"),
        None => label.to_string(),
    }
}

fn finish(out: &mut CypherCompletion) {
    out.items
        .sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::{
        EdgeConnection, EdgeEndpoint, EdgeTable, LabelDef, TableRef, VertexTable,
    };

    fn social() -> PropertyGraph {
        let v = |l: &str, props: &[&str]| VertexTable {
            alias: l.into(),
            table: TableRef::new(None, l),
            key: vec!["id".into()],
            labels: vec![LabelDef::new(l, props)],
        };
        let e = |l: &str, s: &str, d: &str, props: &[&str]| EdgeTable {
            alias: l.into(),
            table: TableRef::new(None, l),
            key: vec!["id".into()],
            connections: vec![EdgeConnection {
                source: EdgeEndpoint {
                    vertex: s.into(),
                    ..Default::default()
                },
                destination: EdgeEndpoint {
                    vertex: d.into(),
                    ..Default::default()
                },
            }],
            labels: vec![LabelDef::new(l, props)],
        };
        let mut g = PropertyGraph::new("social");
        g.dialect = Some(GraphDialect::FalkorDb);
        g.vertex_tables = vec![
            v("Person", &["name", "age"]),
            v("Company", &["name", "founded"]),
            v("My Label", &[]),
        ];
        g.edge_tables = vec![
            e("KNOWS", "Person", "Person", &["since"]),
            e("WORKS_AT", "Person", "Company", &[]),
            e("LOCATED", "Company", "Company", &[]),
        ];
        g
    }

    fn at(text: &str) -> Option<CypherCompletion> {
        let cursor = text.rfind('|').expect("caret");
        let text = format!("{}{}", &text[..cursor], &text[cursor + 1..]);
        complete_falkor(&text, cursor, &[social()])
    }

    fn labels(c: &CypherCompletion) -> Vec<&str> {
        c.items.iter().map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn node_labels_after_colon() {
        let c = at(r#"GRAPH.QUERY social "MATCH (a:P|"#).unwrap();
        assert_eq!(labels(&c), ["Person"]);
        let text = r#"GRAPH.QUERY social "MATCH (a:"#;
        assert_eq!(c.replace_start, text.len());
        let c = at(r#"GRAPH.QUERY social "MATCH (a:|)""#).unwrap();
        assert!(labels(&c).contains(&"My Label"));
        let my = c.items.iter().find(|i| i.label == "My Label").unwrap();
        assert_eq!(my.insert_text, "`My Label`");
    }

    #[test]
    fn relationship_types_prefer_those_leaving_the_source_label() {
        let c = at(r#"GRAPH.RO_QUERY social "MATCH (a:Person)-[:|"#).unwrap();
        let l = labels(&c);
        assert_eq!(l.len(), 3);
        // KNOWS and WORKS_AT leave Person; LOCATED does not.
        assert_eq!(l[2], "LOCATED");
        assert!(c.items[0].detail.contains("from Person"));
        let c = at(r#"GRAPH.QUERY social "MATCH (a:Company)-[:LOCATED]->(b)-[:|"#).unwrap();
        // The node right before the edge has no label: no preference.
        assert!(c.items.iter().all(|i| i.detail == "relationship type"));
        let c = at(r#"GRAPH.QUERY social "MATCH (a)-[e:KNOWS|W|"#).unwrap();
        assert_eq!(labels(&c), ["WORKS_AT"]);
    }

    #[test]
    fn properties_after_dot_and_in_maps() {
        let c = at(r#"GRAPH.QUERY social "MATCH (a:Person) WHERE a.|"#).unwrap();
        assert_eq!(labels(&c), ["age", "name"]);
        // Declared after the caret still counts.
        let c = at(r#"GRAPH.QUERY social "MATCH (c:Company) RETURN c.f|, c.name""#).unwrap();
        assert_eq!(labels(&c), ["founded"]);
        let c = at(r#"GRAPH.QUERY social "CREATE (:Company {na|"#).unwrap();
        assert_eq!(labels(&c), ["name"]);
        let c = at(r#"GRAPH.QUERY social "MATCH ()-[r:KNOWS {|"#).unwrap();
        assert_eq!(labels(&c), ["since"]);
        // Unlabelled variable: every property in the graph.
        let c = at(r#"GRAPH.QUERY social "MATCH (x) RETURN x.|"#).unwrap();
        assert!(labels(&c).contains(&"founded") && labels(&c).contains(&"since"));
    }

    #[test]
    fn procedures_keywords_variables_and_graph_names() {
        let c = at(r#"GRAPH.RO_QUERY social "CALL db.|"#).unwrap();
        assert!(labels(&c).contains(&"labels"));
        assert!(labels(&c).contains(&"relationshipTypes"));
        let c = at(r#"GRAPH.QUERY social "MATCH (person:Person) RET|"#).unwrap();
        assert_eq!(labels(&c), ["RETURN"]);
        let c = at(r#"GRAPH.QUERY social "MATCH (person:Person) RETURN pe|"#).unwrap();
        assert_eq!(labels(&c)[0], "person");
        let c = at(r#"GRAPH.QUERY so|"#).unwrap();
        assert_eq!(labels(&c), ["social"]);
        let c = at(r#"GRAPH.QUERY |"#).unwrap();
        assert_eq!(labels(&c), ["social"]);
    }

    #[test]
    fn hands_back_outside_the_query_and_stays_quiet_in_strings() {
        assert!(at("GRAPH.QU|").is_none());
        assert!(at("GET |").is_none());
        assert!(at(r#"GRAPH.QUERY social "MATCH (n) RETURN n" --c|"#).is_none());
        let c = at(r#"GRAPH.QUERY social "MATCH (n {name: 'Al|"#).unwrap();
        assert!(c.items.is_empty());
        // Unknown graph: nothing for labels, but no fallback to keys.
        let c = at(r#"GRAPH.QUERY other "MATCH (a:|"#).unwrap();
        assert!(c.items.is_empty());
        // Only the caret's line matters.
        let c = at("PING\nGRAPH.QUERY social \"MATCH (a:Pe|\nGET x").unwrap();
        assert_eq!(labels(&c), ["Person"]);
    }

    #[test]
    fn never_panics_on_any_prefix() {
        let line = r#"GRAPH.QUERY "so cial" "MATCH (a:Person {n: 'x'})-[:KNOWS*1..2]->(b) WHERE a.n = \"y\" RETURN b /* c */" --compact"#;
        for i in 0..=line.len() {
            if line.is_char_boundary(i) {
                let _ = complete_falkor(line, i, &[social()]);
            }
        }
    }
}
