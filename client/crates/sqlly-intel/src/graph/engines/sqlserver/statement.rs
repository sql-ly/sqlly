//! Query blocks of a T-SQL script, as far as graph analysis needs them:
//! the select list, the FROM list (tables, aliases, `FOR PATH`, whether a
//! table came in through `JOIN`/`APPLY`) and every `MATCH(…)` predicate
//! parsed with the block's alias map.
//!
//! A query block is one `SELECT` at one parenthesis depth; subqueries are
//! their own blocks. Blocks are found in source order, so the caret's block
//! is the innermost one whose span contains it ([`block_at`]).

use super::lex::{Tok, lex};
use sqlly_lang::graph::TableRef;
use sqlly_lang::graph::pattern::{PatternParse, Span, parse_sqlserver_match};

#[derive(Debug, Clone, PartialEq)]
pub struct FromItem {
    pub table: TableRef,
    pub table_span: Span,
    pub alias: Option<(String, Span)>,
    /// Span of `FOR PATH` when the table is marked for SHORTEST_PATH.
    pub for_path: Option<Span>,
    /// Span of the `JOIN` / `APPLY` keyword next to this table, if any.
    pub joined: Option<Span>,
}

impl FromItem {
    /// The name MATCH uses for this table: its alias, else its table name.
    pub fn name(&self) -> &str {
        self.alias
            .as_ref()
            .map(|(a, _)| a.as_str())
            .unwrap_or(&self.table.name)
    }

    pub fn name_span(&self) -> Span {
        self.alias
            .as_ref()
            .map(|(_, s)| *s)
            .unwrap_or(self.table_span)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchClause {
    pub span: Span,
    /// Text between the parentheses. Pattern spans are relative to
    /// `body_span.start`.
    pub body_span: Span,
    pub closed: bool,
    pub parse: PatternParse,
    /// `OR` / `NOT` directly combined with this MATCH (SQL Server error
    /// 13905).
    pub combined_with: Option<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectExpr {
    /// `*` or `alias.*`.
    Star {
        qualifier: Option<String>,
    },
    /// `alias.column` or a bare `column`.
    Column {
        qualifier: Option<String>,
        column: String,
    },
    /// `STRING_AGG(alias.col, 'sep') WITHIN GROUP (GRAPH PATH)`,
    /// `LAST_VALUE(alias.col) WITHIN GROUP (GRAPH PATH)`, `COUNT(...)`, ...
    PathAgg {
        function: String,
        qualifier: String,
        column: String,
        separator: Option<String>,
    },
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectItem {
    pub span: Span,
    pub expr: SelectExpr,
    /// `AS name`, `name = expr` or a trailing alias.
    pub output: Option<String>,
}

impl SelectItem {
    /// The result column name SQL Server gives this item, when knowable.
    pub fn column_name(&self) -> Option<String> {
        if let Some(o) = &self.output {
            return Some(o.clone());
        }
        match &self.expr {
            SelectExpr::Column { column, .. } => Some(column.clone()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryBlock {
    /// From `SELECT` to the end of the block.
    pub span: Span,
    pub depth: u32,
    pub select: Vec<SelectItem>,
    /// Span of the select list (between SELECT modifiers and FROM).
    pub select_span: Span,
    pub from: Vec<FromItem>,
    /// Span of the FROM list (after the keyword), when there is one.
    pub from_span: Option<Span>,
    pub matches: Vec<MatchClause>,
}

impl QueryBlock {
    pub fn item(&self, name: &str) -> Option<&FromItem> {
        self.from
            .iter()
            .find(|f| f.name().eq_ignore_ascii_case(name))
            .or_else(|| {
                self.from
                    .iter()
                    .find(|f| f.alias.is_none() && f.table.display().eq_ignore_ascii_case(name))
            })
    }

    /// `(name, table)` pairs for [`parse_sqlserver_match`].
    pub fn alias_pairs(&self) -> Vec<(&str, &str)> {
        self.from
            .iter()
            .map(|f| (f.name(), f.table.name.as_str()))
            .collect()
    }
}

const FROM_END: &[&str] = &[
    "where",
    "group",
    "order",
    "having",
    "option",
    "window",
    "union",
    "except",
    "intersect",
];
const JOIN_WORDS: &[&str] = &["join", "apply"];
const NOT_ALIAS: &[&str] = &[
    "on",
    "join",
    "inner",
    "left",
    "right",
    "full",
    "cross",
    "outer",
    "apply",
    "with",
    "where",
    "group",
    "order",
    "having",
    "option",
    "for",
    "union",
    "except",
    "intersect",
    "pivot",
    "unpivot",
    "tablesample",
    "as",
];
const STATEMENT_WORDS: &[&str] = &[
    "go", "create", "alter", "drop", "insert", "update", "delete", "merge", "declare", "set",
    "use", "print", "if", "begin", "end", "exec", "execute", "return", "truncate",
];

fn is_any(t: &Tok, sql: &str, words: &[&str]) -> bool {
    t.kind == super::lex::TokKind::Word && words.iter().any(|w| t.is_word(sql, w))
}

/// Every query block in `sql`, in source order.
pub fn query_blocks(sql: &str) -> Vec<QueryBlock> {
    let toks = lex(sql);
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.is_word(sql, "select") {
            out.push(read_block(sql, &toks, i));
        }
    }
    out
}

/// The innermost block containing `offset`.
pub fn block_at(blocks: &[QueryBlock], offset: usize) -> Option<&QueryBlock> {
    blocks
        .iter()
        .filter(|b| b.span.start <= offset && offset <= b.span.end)
        .max_by_key(|b| (b.depth, b.span.start))
}

fn read_block(sql: &str, toks: &[Tok], start: usize) -> QueryBlock {
    let depth = toks[start].depth;
    // Block end: a token that leaves the depth, `;`, or the next SELECT /
    // statement keyword at the same depth.
    let mut end = toks.len();
    for (j, t) in toks.iter().enumerate().skip(start + 1) {
        if t.depth < depth || (t.depth == depth && t.is_punct(b';')) {
            end = j;
            break;
        }
        if t.depth == depth
            && (t.is_word(sql, "select")
                || (is_any(t, sql, STATEMENT_WORDS)
                    // `END` closes BEGIN..END, `SET` inside UPDATE is not ours.
                    && !toks[j - 1].is_word(sql, "for")))
        {
            end = j;
            break;
        }
    }
    let body = &toks[start..end];
    let span_end = body.last().map_or(toks[start].span.end, |t| t.span.end);
    let at = |t: &Tok| t.depth == depth;

    let from_idx = body
        .iter()
        .position(|t| at(t) && t.is_word(sql, "from"))
        .map(|p| p + start);
    // Select list.
    let mut s = start + 1;
    loop {
        match toks.get(s) {
            Some(t) if s < end && (t.is_word(sql, "distinct") || t.is_word(sql, "all")) => s += 1,
            Some(t) if s < end && t.is_word(sql, "top") => {
                s += 1;
                if toks.get(s).is_some_and(|t| t.is_punct(b'(')) {
                    while s < end && !(toks[s].is_punct(b')') && toks[s].depth == depth) {
                        s += 1;
                    }
                }
                s += 1;
                while s < end
                    && (toks[s].is_word(sql, "percent")
                        || toks[s].is_word(sql, "with")
                        || toks[s].is_word(sql, "ties"))
                {
                    s += 1;
                }
            }
            _ => break,
        }
    }
    let select_end = from_idx.unwrap_or_else(|| {
        (s..end)
            .find(|&j| {
                at(&toks[j]) && is_any(&toks[j], sql, &["into", "where", "group", "order", "union"])
            })
            .unwrap_or(end)
    });
    let select_span = Span::new(
        toks.get(s)
            .filter(|_| s < select_end)
            .map_or(span_end, |t| t.span.start),
        if select_end > s {
            toks[select_end - 1].span.end
        } else {
            span_end
        },
    );
    let select = split_commas(toks, s, select_end, depth)
        .into_iter()
        .map(|(a, b)| read_select_item(sql, &toks[a..b]))
        .collect();

    let mut from = Vec::new();
    let mut from_span = None;
    let mut from_end = end;
    if let Some(f) = from_idx {
        from_end = (f + 1..end)
            .find(|&j| at(&toks[j]) && is_any(&toks[j], sql, FROM_END))
            .or_else(|| {
                // FOR XML / FOR JSON / FOR BROWSE end the FROM list; FOR PATH
                // and FOR SYSTEM_TIME do not.
                (f + 1..end).find(|&j| {
                    at(&toks[j])
                        && toks[j].is_word(sql, "for")
                        && toks.get(j + 1).is_some_and(|n| {
                            n.is_word(sql, "xml")
                                || n.is_word(sql, "json")
                                || n.is_word(sql, "browse")
                        })
                })
            })
            .unwrap_or(end);
        if from_end > f + 1 {
            from_span = Some(Span::new(
                toks[f + 1].span.start,
                toks[from_end - 1].span.end,
            ));
        } else {
            from_span = Some(Span::new(toks[f].span.end, toks[f].span.end));
        }
        // Split on commas and JOIN/APPLY at this depth.
        let mut parts: Vec<(usize, usize, Option<Span>)> = Vec::new();
        let mut a = f + 1;
        let mut joined_by: Option<Span> = None;
        let mut j = f + 1;
        while j < from_end {
            let t = &toks[j];
            if at(t) && t.is_punct(b',') {
                parts.push((a, j, joined_by.take()));
                a = j + 1;
            } else if at(t) && is_any(t, sql, JOIN_WORDS) {
                // Modifiers (INNER/LEFT OUTER/CROSS/...) end the previous part.
                let mut m = j;
                while m > a
                    && is_any(
                        &toks[m - 1],
                        sql,
                        &[
                            "inner", "left", "right", "full", "outer", "cross", "hash", "loop",
                            "merge", "remote",
                        ],
                    )
                {
                    m -= 1;
                }
                parts.push((a, m, joined_by.take()));
                // The table on the left of the join is joined too.
                if let Some(last) = parts.last_mut() {
                    last.2.get_or_insert(t.span);
                }
                joined_by = Some(t.span);
                a = j + 1;
            }
            j += 1;
        }
        parts.push((a, from_end, joined_by.take()));
        for (a, b, joined) in parts {
            if let Some(mut item) = read_from_item(sql, &toks[a..b.max(a)], depth) {
                item.joined = joined;
                from.push(item);
            }
        }
    }

    let mut block = QueryBlock {
        span: Span::new(toks[start].span.start, span_end),
        depth,
        select,
        select_span,
        from,
        from_span,
        matches: Vec::new(),
    };
    let pairs: Vec<(String, String)> = block
        .alias_pairs()
        .into_iter()
        .map(|(a, t)| (a.to_string(), t.to_string()))
        .collect();
    let pair_refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(a, t)| (a.as_str(), t.as_str()))
        .collect();
    let mut j = from_end;
    while j < end {
        let t = &toks[j];
        if at(t) && t.is_word(sql, "match") && toks.get(j + 1).is_some_and(|n| n.is_punct(b'(')) {
            let open = j + 1;
            let close = (open + 1..end).find(|&k| toks[k].is_punct(b')') && toks[k].depth == depth);
            let body_start = toks[open].span.end;
            let body_end = close.map_or(span_end.max(body_start), |c| toks[c].span.start);
            let body_span = Span::new(body_start, body_end);
            let parse = parse_sqlserver_match(body_span.slice(sql), &pair_refs);
            let before = j.checked_sub(1).map(|p| &toks[p]);
            let after = close
                .and_then(|c| toks.get(c + 1))
                .filter(|_| close.is_some_and(|c| c + 1 < end));
            let combined_with = before
                .filter(|b| b.is_word(sql, "not") || b.is_word(sql, "or"))
                .or_else(|| after.filter(|a| a.is_word(sql, "or")))
                .map(|t| t.span);
            block.matches.push(MatchClause {
                span: Span::new(t.span.start, close.map_or(body_end, |c| toks[c].span.end)),
                body_span,
                closed: close.is_some(),
                parse,
                combined_with,
            });
            j = close.unwrap_or(end);
        }
        j += 1;
    }
    block
}

fn split_commas(toks: &[Tok], a: usize, b: usize, depth: u32) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut s = a;
    for (j, t) in toks.iter().enumerate().take(b).skip(a) {
        if t.depth == depth && t.is_punct(b',') {
            out.push((s, j));
            s = j + 1;
        }
    }
    if s < b {
        out.push((s, b));
    }
    out
}

fn read_select_item(sql: &str, t: &[Tok]) -> SelectItem {
    let span = match (t.first(), t.last()) {
        (Some(a), Some(b)) => Span::new(a.span.start, b.span.end),
        _ => Span::new(0, 0),
    };
    let mut body = t;
    let mut output = None;
    // `name = expr`
    if t.len() >= 3 && t[0].is_ident() && t[1].is_punct(b'=') {
        output = Some(t[0].ident(sql));
        body = &t[2..];
    } else if t.len() >= 2 {
        let n = t.len();
        let last = &t[n - 1];
        let prev = &t[n - 2];
        if prev.is_word(sql, "as") && (last.is_ident() || last.kind == super::lex::TokKind::Str) {
            output = Some(unquote_str(last.text(sql)));
            body = &t[..n - 2];
        } else if last.is_ident()
            && !last.is_word(sql, "end")
            && (prev.is_punct(b')')
                || prev.is_ident()
                || prev.kind == super::lex::TokKind::Str
                || prev.kind == super::lex::TokKind::Number)
            && !prev.is_punct(b'.')
        {
            output = Some(last.ident(sql));
            body = &t[..n - 1];
        }
    }
    SelectItem {
        span,
        expr: read_select_expr(sql, body),
        output,
    }
}

fn unquote_str(s: &str) -> String {
    if s.starts_with('\'') || s.starts_with("N'") || s.starts_with("n'") {
        let inner = s.trim_start_matches(['N', 'n']).trim_start_matches('\'');
        return inner.strip_suffix('\'').unwrap_or(inner).replace("''", "'");
    }
    super::lex::unquote(s)
}

fn read_select_expr(sql: &str, t: &[Tok]) -> SelectExpr {
    match t {
        [s] if s.is_punct(b'*') => SelectExpr::Star { qualifier: None },
        [q, d, s] if q.is_ident() && d.is_punct(b'.') && s.is_punct(b'*') => SelectExpr::Star {
            qualifier: Some(q.ident(sql)),
        },
        [c] if c.is_ident() => SelectExpr::Column {
            qualifier: None,
            column: c.ident(sql),
        },
        [q, d, c] if q.is_ident() && d.is_punct(b'.') && c.is_ident() => SelectExpr::Column {
            qualifier: Some(q.ident(sql)),
            column: c.ident(sql),
        },
        [f, open, rest @ ..]
            if f.kind == super::lex::TokKind::Word && open.is_punct(b'(') && rest.len() >= 4 =>
        {
            // f ( q . c [, 'sep'] ) WITHIN GROUP ( GRAPH PATH )
            let close = rest
                .iter()
                .position(|x| x.is_punct(b')') && x.depth == open.depth);
            let Some(close) = close else {
                return SelectExpr::Other;
            };
            let args = &rest[..close];
            let tail = &rest[close + 1..];
            let is_graph_path = tail.len() == 6
                && tail[0].is_word(sql, "within")
                && tail[1].is_word(sql, "group")
                && tail[2].is_punct(b'(')
                && tail[3].is_word(sql, "graph")
                && tail[4].is_word(sql, "path")
                && tail[5].is_punct(b')');
            if !is_graph_path {
                return SelectExpr::Other;
            }
            let (qualifier, column, rest_args) = match args {
                [q, d, c, rest @ ..] if q.is_ident() && d.is_punct(b'.') && c.is_ident() => {
                    (q.ident(sql), c.ident(sql), rest)
                }
                // CAST(q.c AS type) inside the aggregate.
                [cast, o, q, d, c, ..]
                    if cast.is_word(sql, "cast")
                        && o.is_punct(b'(')
                        && q.is_ident()
                        && d.is_punct(b'.')
                        && c.is_ident() =>
                {
                    let after = args
                        .iter()
                        .position(|x| x.is_punct(b')') && x.depth == o.depth)
                        .map_or(&args[args.len()..], |p| &args[p + 1..]);
                    (q.ident(sql), c.ident(sql), after)
                }
                _ => return SelectExpr::Other,
            };
            let separator = match rest_args {
                [comma, s, ..] if comma.is_punct(b',') && s.kind == super::lex::TokKind::Str => {
                    Some(unquote_str(s.text(sql)))
                }
                _ => None,
            };
            SelectExpr::PathAgg {
                function: f.text(sql).to_ascii_lowercase(),
                qualifier,
                column,
                separator,
            }
        }
        _ => SelectExpr::Other,
    }
}

fn read_from_item(sql: &str, t: &[Tok], depth: u32) -> Option<FromItem> {
    let first = t.first()?;
    if first.is_punct(b'(') && first.depth == depth {
        // Derived table: `(SELECT …) AS x`.
        let close = t
            .iter()
            .position(|x| x.is_punct(b')') && x.depth == depth)?;
        let rest = &t[close + 1..];
        let alias_tok = rest
            .iter()
            .find(|x| x.depth == depth && x.is_ident() && !x.is_word(sql, "as"))?;
        return Some(FromItem {
            table: TableRef::new(None, ""),
            table_span: Span::new(first.span.start, t[close].span.end),
            alias: Some((alias_tok.ident(sql), alias_tok.span)),
            for_path: None,
            joined: None,
        });
    }
    if !first.is_ident() || first.depth != depth {
        return None;
    }
    // Dotted name: up to four parts.
    let mut parts: Vec<(String, Span)> = vec![(first.ident(sql), first.span)];
    let mut i = 1;
    while i + 1 < t.len() && t[i].is_punct(b'.') && t[i + 1].is_ident() {
        parts.push((t[i + 1].ident(sql), t[i + 1].span));
        i += 2;
    }
    // Table-valued function or hint: skip its parentheses.
    if t.get(i).is_some_and(|x| x.is_punct(b'(')) {
        let d = t[i].depth;
        i += 1;
        while i < t.len() && !(t[i].is_punct(b')') && t[i].depth == d) {
            i += 1;
        }
        i += 1;
    }
    let table_span = Span::new(
        parts[0].1.start,
        parts.last().map_or(first.span.end, |p| p.1.end),
    );
    let name = parts.last().map(|p| p.0.clone()).unwrap_or_default();
    let schema = (parts.len() >= 2).then(|| parts[parts.len() - 2].0.clone());
    let mut alias = None;
    let mut for_path = None;
    while i < t.len() {
        let x = &t[i];
        if x.depth != depth {
            i += 1;
            continue;
        }
        if x.is_word(sql, "for") && t.get(i + 1).is_some_and(|n| n.is_word(sql, "path")) {
            for_path = Some(Span::new(x.span.start, t[i + 1].span.end));
            i += 2;
            continue;
        }
        if x.is_word(sql, "as") {
            i += 1;
            continue;
        }
        if alias.is_none() && x.is_ident() && !is_any(x, sql, NOT_ALIAS) {
            alias = Some((x.ident(sql), x.span));
            i += 1;
            continue;
        }
        if x.is_word(sql, "with") {
            // Table hints: WITH (NOLOCK).
            i += 1;
            continue;
        }
        if x.is_word(sql, "on") {
            break;
        }
        i += 1;
    }
    Some(FromItem {
        table: TableRef::new(schema.as_deref(), &name),
        table_span,
        alias,
        for_path,
        joined: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::pattern::PathSearch;

    #[test]
    fn reads_from_aliases_for_path_and_match() {
        let sql = "SELECT p1.name, STRING_AGG(p2.name, '->') WITHIN GROUP (GRAPH PATH) AS friends\nFROM dbo.Person AS p1, dbo.friendOf FOR PATH f, Person FOR PATH p2\nWHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+)) AND p1.name = 'Alice'";
        let blocks = query_blocks(sql);
        assert_eq!(blocks.len(), 1);
        let b = &blocks[0];
        let names: Vec<&str> = b.from.iter().map(FromItem::name).collect();
        assert_eq!(names, vec!["p1", "f", "p2"]);
        assert_eq!(b.from[0].table.schema.as_deref(), Some("dbo"));
        assert!(b.from[0].for_path.is_none());
        assert!(b.from[1].for_path.is_some());
        assert_eq!(b.matches.len(), 1);
        let m = &b.matches[0];
        assert!(m.parse.is_ok(), "{:?}", m.parse.errors);
        assert_eq!(
            m.parse.pattern.paths[0].search,
            Some(PathSearch::AnyShortest)
        );
        assert_eq!(
            b.select[1].expr,
            SelectExpr::PathAgg {
                function: "string_agg".into(),
                qualifier: "p2".into(),
                column: "name".into(),
                separator: Some("->".into()),
            }
        );
        assert_eq!(b.select[1].output.as_deref(), Some("friends"));
        assert_eq!(
            b.select[0].expr,
            SelectExpr::Column {
                qualifier: Some("p1".into()),
                column: "name".into()
            }
        );
    }

    #[test]
    fn joins_or_and_not_are_recorded() {
        let sql =
            "SELECT * FROM Person p1 JOIN friendOf f ON 1=1, Person p2 WHERE NOT MATCH(p1-(f)->p2)";
        let b = &query_blocks(sql)[0];
        assert!(b.from[0].joined.is_some());
        assert!(b.from[1].joined.is_some());
        assert!(b.from[2].joined.is_none());
        assert_eq!(b.matches[0].combined_with.unwrap().slice(sql), "NOT");
        let sql = "SELECT 1 FROM A a, e e, B b WHERE MATCH(a-(e)->b) OR a.x = 1";
        let b = &query_blocks(sql)[0];
        assert_eq!(b.matches[0].combined_with.unwrap().slice(sql), "OR");
    }

    #[test]
    fn subqueries_are_separate_blocks() {
        let sql = "SELECT x.n FROM (SELECT p.name AS n FROM Person p, likes l, Food f WHERE MATCH(p-(l)->f)) x; SELECT 2";
        let blocks = query_blocks(sql);
        assert_eq!(blocks.len(), 3);
        let inner = block_at(&blocks, sql.find("MATCH").unwrap()).unwrap();
        assert_eq!(inner.depth, 1);
        assert_eq!(inner.from.len(), 3);
        assert_eq!(inner.matches.len(), 1);
        assert_eq!(blocks[0].from.len(), 1);
        assert_eq!(blocks[0].from[0].name(), "x");
        assert_eq!(blocks[2].span.slice(sql), "SELECT 2");
    }

    #[test]
    fn select_item_names() {
        let sql = "SELECT TOP (5) p.$node_id, p.id pid, n = p.name, COUNT(*) AS c FROM Person p";
        let b = &query_blocks(sql)[0];
        let names: Vec<Option<String>> = b.select.iter().map(SelectItem::column_name).collect();
        assert_eq!(
            names,
            vec![
                Some("$node_id".into()),
                Some("pid".into()),
                Some("n".into()),
                Some("c".into())
            ]
        );
    }

    #[test]
    fn garbage_never_panics() {
        for s in [
            "select",
            "select from",
            "select * from (",
            "select * from a for",
            "select * from a where match(",
            "select * from a where match(a-(",
            "select from , , join",
            "SELECT f(",
            "select x as",
        ] {
            let _ = query_blocks(s);
        }
    }
}
