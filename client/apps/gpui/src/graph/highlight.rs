//! Graph-context highlighting.
//!
//! Feature 1: overlay graph syntax on top of [`crate::sql_syntax`]'s tokens
//! inside the graph sites [`sqlly_intel::graph::sites`] finds —
//! `GRAPH_TABLE (…)`, `CREATE / ALTER / DROP PROPERTY GRAPH`, SQL Server
//! `MATCH (…)`, AGE `cypher()` bodies (otherwise one long string), bare
//! Cypher statements and FalkorDB `GRAPH.QUERY` lines. Labels paint as
//! types, graph keywords and relationship arrows as keywords, pattern
//! variables as variables. Words like `edge`, `label` or `path` are only
//! keywords inside those sites, so ordinary columns with those names keep
//! their plain colour. Owner: see `docs/graph/ownership.md`.
//!
//! The editor computes [`graph_highlights`] once per edit (cached with the
//! content revision) and [`line_overlay`] slices it per painted line, so a
//! keystroke costs one statement-aware scan, and only when the text holds
//! graph syntax at all.

use gpui::{Font, TextRun};
use sqlly_intel::graph::sites::{GraphSite, Host, SiteKind, find_graph_sites};
use sqlly_lang::graph::GraphDialect;
use sqlly_lang::graph::keywords::{graph_functions, is_graph_keyword};
use sqlly_lang::graph::pattern::lexer::{Tok, TokKind, lex};
use sqlly_lang::graph::{PatternSyntax, pattern::Span};

use crate::sql_syntax::SyntaxTokenKind;
use crate::theme::Theme;

/// One overlay span: `None` paints plain text (used to undo the string
/// colour over an AGE `$$ … $$` body before its tokens are painted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphHighlight {
    pub start: usize,
    pub end: usize,
    pub kind: Option<SyntaxTokenKind>,
}

/// The editor's per-revision cache: (content revision, engine, spans).
pub type GraphHighlightCache = std::cell::RefCell<
    Option<(
        u64,
        sqlly_lang::sqlmodel::DatabaseType,
        std::rc::Rc<Vec<GraphHighlight>>,
    )>,
>;

/// Every overlay span of `text`, in paint order (a plain cover before the
/// tokens on top of it), sorted by start within each layer.
pub fn graph_highlights(text: &str, host: Host) -> Vec<GraphHighlight> {
    let mut out = Vec::new();
    for site in find_graph_sites(text, host) {
        site_highlights(text, &site, &mut out);
    }
    out
}

/// The overlay spans that touch `[line_start, line_end)`, relative to the
/// line, in paint order.
pub fn line_overlay(
    all: &[GraphHighlight],
    line_start: usize,
    line_end: usize,
) -> Vec<GraphHighlight> {
    all.iter()
        .filter(|h| h.start < line_end && h.end > line_start)
        .map(|h| GraphHighlight {
            start: h.start.max(line_start) - line_start,
            end: h.end.min(line_end) - line_start,
            kind: h.kind,
        })
        .filter(|h| h.end > h.start)
        .collect()
}

/// A short, stable signature of a line's overlay for the shaped-line cache
/// key: the same text highlights differently inside and outside a graph.
pub fn overlay_key(overlay: &[GraphHighlight]) -> String {
    use std::fmt::Write as _;
    let mut key = String::with_capacity(overlay.len() * 8);
    for h in overlay {
        let k = match h.kind {
            None => 'p',
            Some(SyntaxTokenKind::Keyword) => 'k',
            Some(SyntaxTokenKind::Type) => 't',
            Some(SyntaxTokenKind::Function) => 'f',
            Some(SyntaxTokenKind::Constant) => 'c',
            Some(SyntaxTokenKind::Variable) => 'v',
            Some(SyntaxTokenKind::Number) => 'n',
            Some(SyntaxTokenKind::String) => 's',
            Some(SyntaxTokenKind::Comment) => 'm',
        };
        let _ = write!(key, "{k}{}-{};", h.start, h.end);
    }
    key
}

/// Recolour `runs` (whose lengths sum to the line length) with the line's
/// overlay, later spans winning. Run lengths still sum to the same total.
///
/// A plain (`None`) span only undoes the string colour: when the base
/// highlighter already tokenised a Cypher body (the AGE `cypher()` and
/// FalkorDB `GRAPH.*` line highlighters do), its comments and numbers stay.
pub fn restyle_runs(runs: Vec<TextRun>, overlay: &[GraphHighlight], _font: &Font) -> Vec<TextRun> {
    let mut runs = runs;
    let string_color = Theme::syntax_color(SyntaxTokenKind::String);
    for h in overlay {
        let color = match h.kind {
            Some(kind) => Theme::syntax_color(kind),
            None => Theme::text(),
        };
        let mut next = Vec::with_capacity(runs.len() + 2);
        let mut offset = 0usize;
        for run in runs {
            let (rs, re) = (offset, offset + run.len);
            offset = re;
            if re <= h.start || rs >= h.end || (h.kind.is_none() && run.color != string_color) {
                next.push(run);
                continue;
            }
            if rs < h.start {
                let mut before = run.clone();
                before.len = h.start - rs;
                next.push(before);
            }
            let mut mid = run.clone();
            mid.len = re.min(h.end) - rs.max(h.start);
            mid.color = color;
            next.push(mid);
            if re > h.end {
                let mut after = run;
                after.len = re - h.end;
                next.push(after);
            }
        }
        runs = next;
    }
    runs
}

fn push(out: &mut Vec<GraphHighlight>, span: Span, kind: Option<SyntaxTokenKind>) {
    if span.end > span.start {
        out.push(GraphHighlight {
            start: span.start,
            end: span.end,
            kind,
        });
    }
}

fn site_highlights(text: &str, site: &GraphSite, out: &mut Vec<GraphHighlight>) {
    match site.kind {
        SiteKind::GraphTable => {
            // `GRAPH_TABLE` itself and the pattern; the COLUMNS list is
            // ordinary SQL the base highlighter already handles.
            let end = site
                .columns
                .map_or(site.body.end, |c| c.start)
                .min(text.len());
            let region = Span::new(site.span.start, end);
            tokens_in(
                text,
                region,
                PatternSyntax::SqlPgq,
                GraphDialect::PgPgq,
                out,
            );
        }
        SiteKind::Ddl => ddl_tokens(text, site.span, out),
        SiteKind::SqlServerMatch => {
            tokens_in(
                text,
                site.span,
                PatternSyntax::SqlServerMatch,
                GraphDialect::SqlServer,
                out,
            );
        }
        SiteKind::AgeCypher | SiteKind::FalkorQuery => {
            // The body is a string to the base highlighter: plain first,
            // then the Cypher tokens on top.
            push(out, site.body, None);
            let dialect = if site.kind == SiteKind::AgeCypher {
                GraphDialect::PgAge
            } else {
                GraphDialect::FalkorDb
            };
            tokens_in(text, site.body, PatternSyntax::Cypher, dialect, out);
        }
        SiteKind::BareCypher => {
            tokens_in(
                text,
                site.span,
                PatternSyntax::Cypher,
                GraphDialect::FalkorDb,
                out,
            );
        }
    }
}

fn is_arrow_part(k: TokKind) -> bool {
    matches!(
        k,
        TokKind::Minus | TokKind::Lt | TokKind::Gt | TokKind::Tilde
    )
}

/// Classify the tokens of `text[region]` as graph syntax.
fn tokens_in(
    text: &str,
    region: Span,
    syntax: PatternSyntax,
    dialect: GraphDialect,
    out: &mut Vec<GraphHighlight>,
) {
    let slice = region.slice(text);
    let toks: Vec<Tok> = lex(slice, syntax).tokens;
    let functions = graph_functions(dialect);
    let at = region.start;
    let word = |t: &Tok| t.span.slice(slice);
    // Bracket stack: what each open bracket is.
    let mut stack: Vec<TokKind> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| toks[j]);
        let next = toks.get(i + 1).copied();
        let span = t.span.shifted(at);
        match t.kind {
            TokKind::LParen | TokKind::LBracket | TokKind::LBrace => stack.push(t.kind),
            TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                stack.pop();
            }
            TokKind::Str => push(out, span, Some(SyntaxTokenKind::String)),
            TokKind::Number => push(out, span, Some(SyntaxTokenKind::Number)),
            TokKind::Param => push(out, span, Some(SyntaxTokenKind::Variable)),
            k if is_arrow_part(k) => {
                // Only when glued to a bracket or another arrow piece:
                // `a.x - 1` stays arithmetic.
                let glued = |o: Option<Tok>, before: bool| {
                    o.is_some_and(|o| {
                        let touching = if before {
                            o.span.end == t.span.start
                        } else {
                            o.span.start == t.span.end
                        };
                        touching
                            && (is_arrow_part(o.kind)
                                || matches!(
                                    o.kind,
                                    TokKind::LParen
                                        | TokKind::RParen
                                        | TokKind::LBracket
                                        | TokKind::RBracket
                                ))
                    })
                };
                if glued(prev, true) || glued(next, false) {
                    push(out, span, Some(SyntaxTokenKind::Keyword));
                }
            }
            TokKind::Ident { quoted } => {
                let w = word(t);
                let in_brace = stack.last() == Some(&TokKind::LBrace);
                let in_element = matches!(stack.last(), Some(TokKind::LParen | TokKind::LBracket));
                let after = |k: TokKind| prev.is_some_and(|p| p.kind == k);
                let after_word = |kw: &str| {
                    prev.is_some_and(|p| {
                        p.kind == (TokKind::Ident { quoted: false })
                            && word(&p).eq_ignore_ascii_case(kw)
                    })
                };
                // Labels: after IS, `:` (not in a property map), or a label
                // operator following one.
                let label = (after_word("is") && in_element)
                    || (after(TokKind::Colon) && !in_brace && in_element)
                    || ((after(TokKind::Pipe) || after(TokKind::Amp) || after(TokKind::Bang))
                        && in_element);
                if label {
                    push(out, span, Some(SyntaxTokenKind::Type));
                    continue;
                }
                if after(TokKind::Dot) || quoted {
                    continue;
                }
                // Variable declared at the start of an element.
                let declares = in_element
                    && (after(TokKind::LParen) || after(TokKind::LBracket))
                    && next.is_some_and(|n| {
                        matches!(
                            n.kind,
                            TokKind::Colon | TokKind::RParen | TokKind::RBracket | TokKind::LBrace
                        ) || (n.kind == (TokKind::Ident { quoted: false })
                            && ["is", "where"]
                                .iter()
                                .any(|k| word(&n).eq_ignore_ascii_case(k)))
                    })
                    && syntax != PatternSyntax::SqlServerMatch;
                if declares {
                    push(out, span, Some(SyntaxTokenKind::Variable));
                    continue;
                }
                let lower = w.to_ascii_lowercase();
                if next.is_some_and(|n| n.kind == TokKind::LParen && n.span.start == t.span.end)
                    && functions.contains(&lower.as_str())
                {
                    push(out, span, Some(SyntaxTokenKind::Function));
                    continue;
                }
                // A word in a property map key slot is a key, not a keyword.
                if in_brace && next.is_some_and(|n| n.kind == TokKind::Colon) {
                    continue;
                }
                if is_graph_keyword(w, dialect) || lower == "graph_table" {
                    push(out, span, Some(SyntaxTokenKind::Keyword));
                }
            }
            _ => {}
        }
    }
}

/// DDL: clause keywords at the statement / element-list level, label names
/// after LABEL; names inside KEY / PROPERTIES lists stay plain.
fn ddl_tokens(text: &str, region: Span, out: &mut Vec<GraphHighlight>) {
    let slice = region.slice(text);
    let toks = lex(slice, PatternSyntax::SqlPgq).tokens;
    let mut depth = 0i32;
    let word = |t: &Tok| t.span.slice(slice);
    for (i, t) in toks.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| toks[j]);
        let span = t.span.shifted(region.start);
        match t.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth -= 1,
            TokKind::Str => push(out, span, Some(SyntaxTokenKind::String)),
            TokKind::Ident { quoted: false } if depth <= 1 => {
                let w = word(t);
                let prev_word = prev
                    .filter(|p| p.kind == (TokKind::Ident { quoted: false }))
                    .map(|p| word(&p).to_ascii_lowercase());
                if prev_word.as_deref() == Some("label") {
                    push(out, span, Some(SyntaxTokenKind::Type));
                    continue;
                }
                // The first word of an element is its table name.
                let element_start = depth == 1
                    && prev.is_some_and(|p| matches!(p.kind, TokKind::LParen | TokKind::Comma));
                let name_slot = matches!(
                    prev_word.as_deref(),
                    Some("as" | "references" | "graph" | "exists" | "source" | "destination")
                ) && !matches!(w.to_ascii_lowercase().as_str(), "key" | "if");
                if element_start || name_slot {
                    continue;
                }
                if is_graph_keyword(w, GraphDialect::PgPgq)
                    || [
                        "create",
                        "alter",
                        "drop",
                        "or",
                        "replace",
                        "temp",
                        "temporary",
                        "if",
                        "not",
                        "exists",
                        "add",
                        "cascade",
                        "restrict",
                        "options",
                        "in",
                    ]
                    .iter()
                    .any(|k| k.eq_ignore_ascii_case(w))
                {
                    push(out, span, Some(SyntaxTokenKind::Keyword));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlmodel::Dialect;

    fn spans(text: &str, host: Host) -> Vec<(String, Option<SyntaxTokenKind>)> {
        graph_highlights(text, host)
            .into_iter()
            .map(|h| (text[h.start..h.end].to_string(), h.kind))
            .collect()
    }

    fn kind_of(all: &[(String, Option<SyntaxTokenKind>)], word: &str) -> Option<SyntaxTokenKind> {
        all.iter()
            .rev()
            .find(|(w, _)| w == word)
            .and_then(|(_, k)| *k)
    }

    const PG: Host = Host::Sql(Dialect::Postgres);

    #[test]
    fn graph_table_labels_keywords_arrows_variables() {
        let sql = "SELECT label FROM GRAPH_TABLE (social MATCH (a IS Person)-[e IS Knows]->(b:Person) WHERE a.age - 1 > 2 COLUMNS (a.name AS label)) g";
        let s = spans(sql, PG);
        assert_eq!(kind_of(&s, "GRAPH_TABLE"), Some(SyntaxTokenKind::Keyword));
        assert_eq!(kind_of(&s, "MATCH"), Some(SyntaxTokenKind::Keyword));
        assert_eq!(kind_of(&s, "Person"), Some(SyntaxTokenKind::Type));
        assert_eq!(kind_of(&s, "Knows"), Some(SyntaxTokenKind::Type));
        assert_eq!(kind_of(&s, "a"), Some(SyntaxTokenKind::Variable));
        assert_eq!(kind_of(&s, "e"), Some(SyntaxTokenKind::Variable));
        assert_eq!(kind_of(&s, "IS"), Some(SyntaxTokenKind::Keyword));
        assert!(
            s.iter()
                .any(|(w, k)| w == ">" && *k == Some(SyntaxTokenKind::Keyword))
        );
        // The arithmetic minus in WHERE is not an arrow.
        let minus_kw = s
            .iter()
            .filter(|(w, k)| w == "-" && *k == Some(SyntaxTokenKind::Keyword))
            .count();
        assert_eq!(minus_kw, 2, "{s:?}");
        // `label` outside the graph site (and as a COLUMNS alias) is plain.
        assert!(kind_of(&s, "label").is_none(), "{s:?}");
        assert!(kind_of(&s, "social").is_none());
    }

    #[test]
    fn age_body_is_uncovered_then_tokenised() {
        let sql = "SELECT * FROM cypher('social', $$ MATCH (a:Person {name: 'Ana'})-[:KNOWS*1..2]->(b) RETURN b.name, count(b) $$) AS (n agtype)";
        let all = graph_highlights(sql, PG);
        assert_eq!(all[0].kind, None, "plain cover first");
        assert_eq!(
            &sql[all[0].start..all[0].end],
            " MATCH (a:Person {name: 'Ana'})-[:KNOWS*1..2]->(b) RETURN b.name, count(b) "
        );
        let s = spans(sql, PG);
        assert_eq!(kind_of(&s, "MATCH"), Some(SyntaxTokenKind::Keyword));
        assert_eq!(kind_of(&s, "RETURN"), Some(SyntaxTokenKind::Keyword));
        assert_eq!(kind_of(&s, "Person"), Some(SyntaxTokenKind::Type));
        assert_eq!(kind_of(&s, "KNOWS"), Some(SyntaxTokenKind::Type));
        assert_eq!(kind_of(&s, "'Ana'"), Some(SyntaxTokenKind::String));
        assert_eq!(kind_of(&s, "count"), Some(SyntaxTokenKind::Function));
        // A property-map key is not a label.
        assert!(kind_of(&s, "name").is_none(), "{s:?}");
    }

    #[test]
    fn ddl_keywords_and_label_names() {
        let sql = "CREATE PROPERTY GRAPH social VERTEX TABLES (edge KEY (label) LABEL Person PROPERTIES (path)) EDGE TABLES (knows SOURCE KEY (a) REFERENCES edge (id) DESTINATION edge LABEL Knows)";
        let s = spans(sql, PG);
        for kw in [
            "CREATE",
            "PROPERTY",
            "GRAPH",
            "VERTEX",
            "TABLES",
            "KEY",
            "LABEL",
            "PROPERTIES",
            "SOURCE",
            "REFERENCES",
            "DESTINATION",
        ] {
            assert_eq!(
                kind_of(&s, kw),
                Some(SyntaxTokenKind::Keyword),
                "{kw} {s:?}"
            );
        }
        assert_eq!(kind_of(&s, "Person"), Some(SyntaxTokenKind::Type));
        assert_eq!(kind_of(&s, "Knows"), Some(SyntaxTokenKind::Type));
        // Table and column names that spell keywords stay plain.
        assert!(kind_of(&s, "edge").is_none(), "{s:?}");
        assert!(kind_of(&s, "path").is_none(), "{s:?}");
        assert!(kind_of(&s, "label").is_none(), "{s:?}");
    }

    #[test]
    fn sqlserver_and_falkor() {
        let ms =
            "SELECT 1 FROM Person p, knows k, Person q WHERE MATCH(SHORTEST_PATH(p(-(k)->q)+))";
        let s = spans(ms, Host::Sql(Dialect::SqlServer));
        assert_eq!(kind_of(&s, "SHORTEST_PATH"), Some(SyntaxTokenKind::Keyword));
        assert_eq!(kind_of(&s, "MATCH"), Some(SyntaxTokenKind::Keyword));
        let f = "GRAPH.QUERY social \"MATCH (a:Person) RETURN a\"";
        let s = spans(f, Host::Commands);
        assert_eq!(s[0].1, None);
        assert_eq!(kind_of(&s, "Person"), Some(SyntaxTokenKind::Type));
        assert_eq!(kind_of(&s, "RETURN"), Some(SyntaxTokenKind::Keyword));
    }

    #[test]
    fn ordinary_sql_has_no_overlay() {
        assert!(graph_highlights("SELECT edge, label, path FROM t WHERE node = 1", PG).is_empty());
        assert!(
            graph_highlights(
                "SELECT * FROM t WHERE MATCH(a) AGAINST ('x')",
                Host::Sql(Dialect::MySql)
            )
            .is_empty()
        );
    }

    #[test]
    fn line_slicing_and_restyle_keep_lengths() {
        let sql = "SELECT *\nFROM GRAPH_TABLE (g\n  MATCH (a IS Person)\n  COLUMNS (a.id)) x";
        let all = graph_highlights(sql, PG);
        let line_start = sql.find("  MATCH").unwrap();
        let line_end = line_start + "  MATCH (a IS Person)".len();
        let line = line_overlay(&all, line_start, line_end);
        assert!(line.iter().all(|h| h.end <= line_end - line_start));
        assert!(!overlay_key(&line).is_empty());
        let font = gpui::font("monospace");
        let run = |len: usize| TextRun {
            len,
            font: font.clone(),
            color: Theme::text(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let total = line_end - line_start;
        let runs = restyle_runs(vec![run(5), run(total - 5)], &line, &font);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), total);
        assert!(runs.len() > 2);
    }

    #[test]
    fn plain_cover_only_undoes_string_colour() {
        let font = gpui::font("monospace");
        let run = |len: usize, color| TextRun {
            len,
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let comment = Theme::syntax_color(SyntaxTokenKind::Comment);
        let string = Theme::syntax_color(SyntaxTokenKind::String);
        let cover = [GraphHighlight {
            start: 0,
            end: 10,
            kind: None,
        }];
        let runs = restyle_runs(vec![run(4, comment), run(6, string)], &cover, &font);
        assert_eq!(
            runs[0].color, comment,
            "a base-highlighter comment survives"
        );
        assert_eq!(
            runs[1].color,
            Theme::text(),
            "a string-coloured body is uncovered"
        );
    }
}
