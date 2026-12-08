//! Translators between graph query forms.
//!
//! - [`cypher`] — feature 15: Cypher (`MATCH … RETURN`, including Apache AGE
//!   `cypher()` calls and FalkorDB `GRAPH.QUERY`) to SQL/PGQ `GRAPH_TABLE`
//!   and SQL Server `MATCH`.
//! - [`cte`] — feature 16: path patterns ↔ recursive CTEs, and the CTE
//!   fallback for engines without graph support (or without path
//!   quantifiers).
//! - [`graph_ddl`] — reads `CREATE PROPERTY GRAPH` text into the
//!   [`PropertyGraph`] the translators map labels and keys against.
//!
//! Both translators start from the shared `GraphPattern` AST and
//! `render_pattern`. They are pure text-to-text: they never execute
//! anything, and everything they could not translate exactly comes back as
//! a [`TranslateNote`] (and as a comment in the generated SQL) instead of a
//! silent guess.

pub mod cte;
pub mod cypher;
pub mod graph_ddl;

use serde::Serialize;
use sqlly_lang::graph::{GraphDialect, PropertyGraph, name_eq};
use sqlly_lang::sqllex::{StrictLexer, TokenKind};
use sqlly_lang::sqlmodel::Dialect;

use sqlly_lang::sqllex::dialect_tables::is_keyword;

pub use cte::{CteRewrite, CteRewriteError, FallbackOptions, PatternLowering};
pub use cypher::{CypherConversion, CypherSource, CypherTarget, convert_cypher};
pub use graph_ddl::parse_create_property_graphs;

/// How much a note matters to the person reading the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum NoteSeverity {
    /// What the translator decided (label mapping, graph picked).
    Info,
    /// Translated, but the meaning can differ in an edge case.
    Warning,
    /// Left out of the output; the comment says what to do by hand.
    NotConverted,
}

/// One remark about a translation. `text` is English and also appears as a
/// comment in the generated SQL; `key` is stable for UI grouping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TranslateNote {
    pub severity: NoteSeverity,
    pub key: &'static str,
    pub text: String,
}

impl TranslateNote {
    pub fn info(key: &'static str, text: impl Into<String>) -> Self {
        Self {
            severity: NoteSeverity::Info,
            key,
            text: text.into(),
        }
    }

    pub fn warning(key: &'static str, text: impl Into<String>) -> Self {
        Self {
            severity: NoteSeverity::Warning,
            key,
            text: text.into(),
        }
    }

    pub fn not_converted(key: &'static str, text: impl Into<String>) -> Self {
        Self {
            severity: NoteSeverity::NotConverted,
            key,
            text: text.into(),
        }
    }

    /// The comment line this note becomes in generated SQL.
    pub fn comment(&self) -> String {
        let prefix = match self.severity {
            NoteSeverity::Info => "",
            NoteSeverity::Warning => "Check: ",
            NoteSeverity::NotConverted => "NOT CONVERTED: ",
        };
        let text = self.text.replace(['\n', '\r'], " ");
        format!("-- {prefix}{text}")
    }
}

/// Count of notes at or above `severity`.
pub fn count_at_least(notes: &[TranslateNote], severity: NoteSeverity) -> usize {
    notes.iter().filter(|n| n.severity >= severity).count()
}

/// The graph a query refers to: by name first (AGE/FalkorDB graph name,
/// `GRAPH_TABLE` name), else the only graph, else the one whose labels the
/// query uses most. Returns the graph and whether the choice was a guess
/// among several.
pub fn pick_graph<'g>(
    graphs: &'g [PropertyGraph],
    name: Option<&str>,
    labels: &[&str],
) -> Option<(&'g PropertyGraph, bool)> {
    if let Some(name) = name {
        let bare = name.rsplit('.').next().unwrap_or(name);
        let bare = bare.trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']');
        let by_name: Vec<&PropertyGraph> = graphs
            .iter()
            .filter(|g| name_eq(&g.name, bare) || name_eq(&g.qualified_name().display(), name))
            .collect();
        if let Some(g) = by_name.first() {
            return Some((g, by_name.len() > 1));
        }
    }
    match graphs {
        [] => None,
        [only] => Some((only, false)),
        _ => {
            let score = |g: &PropertyGraph| {
                labels
                    .iter()
                    .filter(|l| {
                        g.vertex_labels().iter().any(|x| name_eq(x, l))
                            || g.edge_labels().iter().any(|x| name_eq(x, l))
                    })
                    .count()
            };
            let best = graphs.iter().max_by_key(|g| {
                // max_by_key keeps the last maximum; reverse the index so the
                // first declared graph wins a tie.
                (
                    score(g),
                    usize::MAX - graphs.iter().position(|x| x == *g).unwrap_or(0),
                )
            })?;
            Some((best, true))
        }
    }
}

/// An identifier as SQL text: as written when it is a plain word that is
/// not a keyword, quoted otherwise. Names read from a catalog or DDL keep
/// the spelling they were written with, so this never quotes just to pin
/// case (that would turn Oracle's `org.chart` into `"org"."chart"`).
pub fn ident(dialect: Dialect, name: &str) -> String {
    let plain = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if plain && !is_keyword(name, dialect) {
        return name.to_string();
    }
    match dialect {
        Dialect::SqlServer => format!("[{}]", name.replace(']', "]]")),
        Dialect::MySql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// A table or graph name as SQL text (`schema.name`).
pub fn qualified_sql_name(schema: Option<&str>, name: &str, dialect: Dialect) -> String {
    match schema {
        Some(s) => format!("{}.{}", ident(dialect, s), ident(dialect, name)),
        None => ident(dialect, name),
    }
}

/// The graph's name as SQL text.
pub fn graph_sql_name(g: &PropertyGraph, dialect: Dialect) -> String {
    qualified_sql_name(g.schema.as_deref(), &g.name, dialect)
}

/// Which relational dialect SQL for `d` is written in (FalkorDB has none;
/// PostgreSQL rules are the closest neutral choice).
pub fn graph_sql_dialect(d: GraphDialect) -> Dialect {
    d.sql_dialect().unwrap_or(Dialect::Postgres)
}

/// Whether the dialect runs quantified path patterns (`{1,3}`, `+`, `*`)
/// natively. PostgreSQL 19 beta and SQL Server outside `SHORTEST_PATH` do
/// not; those run through the recursive-CTE fallback.
pub fn native_path_quantifiers(d: GraphDialect) -> bool {
    match d {
        GraphDialect::OraclePgq
        | GraphDialect::DuckPgq
        | GraphDialect::PgAge
        | GraphDialect::FalkorDb => true,
        GraphDialect::PgPgq | GraphDialect::SqlServer => false,
    }
}

// ---- a non-trivia SQL token stream shared by the readers --------------

/// One significant token: `value` is the identifier with quotes removed
/// (or the raw text for anything else).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SqlTok {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    pub raw: String,
    pub value: String,
    /// Whitespace or a comment came right before this token.
    pub space_before: bool,
}

impl SqlTok {
    pub fn is_word(&self, w: &str) -> bool {
        matches!(
            self.kind,
            TokenKind::Keyword | TokenKind::Ident(sqlly_lang::sqllex::IdentQuote::None)
        ) && self.raw.eq_ignore_ascii_case(w)
    }

    pub fn is_name(&self) -> bool {
        matches!(self.kind, TokenKind::Keyword | TokenKind::Ident(_))
    }

    pub fn is_punct(&self, p: &str) -> bool {
        matches!(
            self.kind,
            TokenKind::Operator
                | TokenKind::Comma
                | TokenKind::Semicolon
                | TokenKind::LParen
                | TokenKind::RParen
                | TokenKind::Dot
        ) && self.raw == p
    }
}

pub(crate) fn sql_tokens(text: &str, dialect: Dialect) -> Vec<SqlTok> {
    let mut out = Vec::new();
    let mut space = false;
    for t in StrictLexer::tokenize(text, dialect) {
        if t.is_trivia() {
            space = true;
            continue;
        }
        out.push(SqlTok {
            kind: t.kind,
            start: t.span.start,
            end: t.span.end,
            raw: t.text.to_string(),
            value: t.ident_text().into_owned(),
            space_before: space,
        });
        space = false;
    }
    out
}

/// Re-join tokens, keeping a single space wherever the source had any.
pub(crate) fn join_tokens(toks: &[&SqlTok]) -> String {
    let mut out = String::new();
    for (i, t) in toks.iter().enumerate() {
        if i > 0 && t.space_before {
            out.push(' ');
        }
        out.push_str(&t.raw);
    }
    out
}

/// Number of lines in `text`, ignoring a trailing newline.
pub fn line_count(text: &str) -> usize {
    let t = text.trim_end_matches(['\n', '\r']);
    if t.is_empty() { 0 } else { t.lines().count() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::model::sample_social_graph;

    #[test]
    fn picks_graphs_by_name_then_labels() {
        let social = sample_social_graph();
        let mut other = PropertyGraph::new("other");
        other.schema = Some("s".into());
        let graphs = vec![other.clone(), social.clone()];
        assert_eq!(
            pick_graph(&graphs, Some("SOCIAL"), &[]).unwrap().0.name,
            "social"
        );
        assert_eq!(
            pick_graph(&graphs, Some("s.other"), &[]).unwrap().0.name,
            "other"
        );
        let (g, guessed) = pick_graph(&graphs, None, &["person", "KNOWS"]).unwrap();
        assert_eq!(g.name, "social");
        assert!(guessed);
        assert_eq!(pick_graph(&graphs, None, &[]).unwrap().0.name, "other");
        assert!(pick_graph(&[], Some("x"), &[]).is_none());
        assert_eq!(
            pick_graph(std::slice::from_ref(&social), Some("nope"), &[])
                .unwrap()
                .0
                .name,
            "social"
        );
    }

    #[test]
    fn names_and_notes_render() {
        let mut g = PropertyGraph::new("Chart");
        g.schema = Some("org".into());
        assert_eq!(graph_sql_name(&g, Dialect::Postgres), "org.Chart");
        assert_eq!(ident(Dialect::Postgres, "order"), "\"order\"");
        assert_eq!(ident(Dialect::SqlServer, "a b"), "[a b]");
        assert_eq!(
            TranslateNote::not_converted("x", "a\nb").comment(),
            "-- NOT CONVERTED: a b"
        );
        assert_eq!(line_count("a\nb\n"), 2);
        assert_eq!(line_count(""), 0);
    }
}
