//! Graph syntax classes for the SQL Server editor overlay (feature 1).
//!
//! The base T-SQL highlighter already colours keywords; this adds what it
//! can't know: which words are graph syntax *in context* (`NODE`/`EDGE`
//! only after `AS`, `PATH` only after `FOR`/`GRAPH`, `MATCH` only as a
//! predicate call), the `$node_id`-family pseudo-columns, the graph
//! functions, the arrow punctuation inside `MATCH(…)`, and whether each
//! MATCH name is a node or an edge. One lexer pass plus one pass over the
//! query blocks, so it is cheap enough to run per keystroke.

use super::lex::{TokKind, lex};
use super::statement::query_blocks;
use serde::Serialize;
use sqlly_lang::graph::GraphDialect;
use sqlly_lang::graph::keywords::graph_functions;
use sqlly_lang::graph::pattern::{PathElement, Span, walk};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum GraphTokenClass {
    Keyword,
    PseudoColumn,
    Function,
    /// `-(`, `)->`, `<-(`, `)-` inside MATCH.
    Arrow,
    NodeAlias,
    EdgeAlias,
}

/// True for `$node_id`, `$edge_id`, `$from_id`, `$to_id`, with or without
/// the internal `_<hex>` suffix the catalog shows.
pub fn is_pseudo_column(word: &str) -> bool {
    let w = word.to_ascii_lowercase();
    ["$node_id", "$edge_id", "$from_id", "$to_id"]
        .iter()
        .any(|p| w == *p || (w.starts_with(p) && w.as_bytes().get(p.len()) == Some(&b'_')))
}

/// Graph token spans in `sql`, sorted by start, non-overlapping.
pub fn graph_token_spans(sql: &str) -> Vec<(Span, GraphTokenClass)> {
    let toks = lex(sql);
    let mut out: Vec<(Span, GraphTokenClass)> = Vec::new();
    let functions = graph_functions(GraphDialect::SqlServer);
    for (i, t) in toks.iter().enumerate() {
        if t.kind != TokKind::Word {
            continue;
        }
        let text = t.text(sql);
        let prev = i.checked_sub(1).map(|p| &toks[p]);
        let next = toks.get(i + 1);
        let next_is_paren = next.is_some_and(|n| n.is_punct(b'('));
        let keyword = ((t.is_word(sql, "node") || t.is_word(sql, "edge"))
            && prev.is_some_and(|p| p.is_word(sql, "as")))
            || (t.is_word(sql, "path")
                && prev.is_some_and(|p| p.is_word(sql, "for") || p.is_word(sql, "graph")))
            || (t.is_word(sql, "graph")
                && next.is_some_and(|n| n.is_word(sql, "path"))
                && prev.is_some_and(|p| p.is_punct(b'(')))
            || ((t.is_word(sql, "match")
                || t.is_word(sql, "shortest_path")
                || t.is_word(sql, "last_node")
                || t.is_word(sql, "connection"))
                && next_is_paren);
        let class = if is_pseudo_column(text) {
            Some(GraphTokenClass::PseudoColumn)
        } else if keyword {
            Some(GraphTokenClass::Keyword)
        } else if next_is_paren
            && functions.iter().any(|f| {
                f.starts_with(['o', 'g', 'n', 'e'])
                    && f.contains("_id")
                    && text.eq_ignore_ascii_case(f)
            })
        {
            Some(GraphTokenClass::Function)
        } else {
            None
        };
        if let Some(c) = class {
            out.push((t.span, c));
        }
    }
    // FOR (before PATH) and WITHIN GROUP (before (GRAPH PATH)).
    for (i, t) in toks.iter().enumerate() {
        if t.is_word(sql, "for") && toks.get(i + 1).is_some_and(|n| n.is_word(sql, "path")) {
            out.push((t.span, GraphTokenClass::Keyword));
        }
        if t.is_word(sql, "within")
            && toks.get(i + 1).is_some_and(|n| n.is_word(sql, "group"))
            && toks.get(i + 3).is_some_and(|n| n.is_word(sql, "graph"))
        {
            out.push((t.span, GraphTokenClass::Keyword));
            out.push((toks[i + 1].span, GraphTokenClass::Keyword));
        }
    }
    // MATCH internals: node/edge names and arrows.
    for block in query_blocks(sql) {
        for m in &block.matches {
            let base = m.body_span.start;
            for p in &m.parse.pattern.paths {
                walk(&p.elements, &mut |e| match e {
                    PathElement::Vertex(v) => {
                        if let Some(id) = &v.filler.variable {
                            out.push((id.span.shifted(base), GraphTokenClass::NodeAlias));
                        }
                    }
                    PathElement::Edge(ed) => {
                        let s = ed.span.shifted(base);
                        if let Some(id) = &ed.filler.variable {
                            let v = id.span.shifted(base);
                            // Arrow pieces either side of the edge name.
                            let open_end = sql
                                .get(s.start..v.start)
                                .and_then(|t| t.rfind('('))
                                .map_or(v.start, |k| s.start + k + 1);
                            if s.start < open_end {
                                out.push((Span::new(s.start, open_end), GraphTokenClass::Arrow));
                            }
                            out.push((v, GraphTokenClass::EdgeAlias));
                            let close = sql
                                .get(v.end..s.end)
                                .and_then(|t| t.find(')'))
                                .map_or(s.end, |k| v.end + k);
                            if close < s.end {
                                out.push((Span::new(close, s.end), GraphTokenClass::Arrow));
                            }
                        } else {
                            out.push((s, GraphTokenClass::Arrow));
                        }
                    }
                    PathElement::Group(_) => {}
                });
            }
        }
    }
    out.sort_by_key(|(s, _)| (s.start, s.end));
    // Drop overlaps (keep the first).
    let mut last_end = 0;
    out.retain(|(s, _)| {
        if s.start < last_end {
            return false;
        }
        last_end = s.end;
        true
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classes(sql: &str) -> Vec<(&str, GraphTokenClass)> {
        graph_token_spans(sql)
            .into_iter()
            .map(|(s, c)| (s.slice(sql), c))
            .collect()
    }

    #[test]
    fn ddl_keywords_only_in_context() {
        use GraphTokenClass::*;
        let sql = "CREATE TABLE node (edge int, path int) AS NODE; CREATE TABLE e (CONSTRAINT c CONNECTION (A TO B)) AS EDGE";
        assert_eq!(
            classes(sql),
            vec![
                ("NODE", Keyword),
                ("CONNECTION", Keyword),
                ("EDGE", Keyword)
            ]
        );
    }

    #[test]
    fn match_internals_and_path_aggregates() {
        use GraphTokenClass::*;
        let sql = "SELECT STRING_AGG(p2.name, '->') WITHIN GROUP (GRAPH PATH), p1.$node_id FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+))";
        let got = classes(sql);
        for want in [
            ("WITHIN", Keyword),
            ("GROUP", Keyword),
            ("GRAPH", Keyword),
            ("PATH", Keyword),
            ("$node_id", PseudoColumn),
            ("FOR", Keyword),
            ("MATCH", Keyword),
            ("SHORTEST_PATH", Keyword),
            ("p1", NodeAlias),
            ("-(", Arrow),
            ("f", EdgeAlias),
            (")->", Arrow),
            ("p2", NodeAlias),
        ] {
            assert!(got.contains(&want), "missing {want:?} in {got:?}");
        }
        assert!(
            !got.iter().any(|(t, _)| *t == "'->'"),
            "strings are not arrows"
        );
    }

    #[test]
    fn functions_and_internal_pseudo_columns() {
        let sql = "SELECT OBJECT_ID_FROM_NODE_ID(p.$node_id), p.$node_id_6F2B1A FROM Person p";
        let got = classes(sql);
        assert!(got.contains(&("OBJECT_ID_FROM_NODE_ID", GraphTokenClass::Function)));
        assert!(got.contains(&("$node_id_6F2B1A", GraphTokenClass::PseudoColumn)));
        assert!(is_pseudo_column("$FROM_ID"));
        assert!(!is_pseudo_column("$from_idx"));
    }

    #[test]
    fn left_arrows() {
        let sql = "SELECT 1 FROM City c, livesIn l, Person p WHERE MATCH(c<-(l)-p)";
        let got = classes(sql);
        assert!(got.contains(&("<-(", GraphTokenClass::Arrow)), "{got:?}");
        assert!(got.contains(&(")-", GraphTokenClass::Arrow)), "{got:?}");
    }
}
