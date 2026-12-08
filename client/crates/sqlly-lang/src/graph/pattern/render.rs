//! Render a [`GraphPattern`] back to text in any pattern syntax. The
//! translators (feature 15), snippets (5), designer previews (8) and the
//! formatter (1) build on this; it is intentionally canonical (one space
//! after commas, `IS` labels in SQL/PGQ, `:` in Cypher) rather than
//! layout-preserving.

use super::super::dialect::PatternSyntax;
use super::ast::*;
use serde::{Deserialize, Serialize};

/// Something the target syntax cannot express; the text is still produced
/// with the closest equivalent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenderWarning {
    /// SQL Server has no undirected / either-direction edges.
    DirectionNotSupported(Span),
    /// SQL Server needs an alias on every node and edge.
    MissingVariable(Span),
    /// SQL Server and Cypher have no label expressions beyond what they
    /// spell (SQL Server: none at all — labels are tables).
    LabelExpressionDropped(Span),
    /// Quantifiers outside SHORTEST_PATH, or search prefixes the target
    /// lacks.
    QuantifierNotSupported(Span),
    SearchNotSupported(Span),
    /// Element WHERE / property maps that SQL Server cannot attach inline.
    PredicateDropped(Span),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    pub warnings: Vec<RenderWarning>,
}

pub fn render_pattern(pattern: &GraphPattern, syntax: PatternSyntax) -> Rendered {
    let mut r = Renderer {
        syntax,
        out: String::new(),
        warnings: Vec::new(),
    };
    r.pattern(pattern);
    Rendered {
        text: r.out,
        warnings: r.warnings,
    }
}

/// Render one label expression in SQL/PGQ form (`A|B`, `A&B`, `!A`, `%`).
pub fn render_label_expr_pgq(expr: &LabelExpr) -> String {
    let mut out = String::new();
    label_pgq(expr, &mut out, false);
    out
}

struct Renderer {
    syntax: PatternSyntax,
    out: String,
    warnings: Vec<RenderWarning>,
}

fn quote_if_needed(name: &str, syntax: PatternSyntax) -> String {
    let plain = !name.is_empty()
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if plain {
        return name.to_string();
    }
    match syntax {
        PatternSyntax::Cypher => format!("`{}`", name.replace('`', "``")),
        PatternSyntax::SqlServerMatch => format!("[{}]", name.replace(']', "]]")),
        PatternSyntax::SqlPgq => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

fn label_pgq(expr: &LabelExpr, out: &mut String, nested: bool) {
    match expr {
        LabelExpr::Label(i) => out.push_str(&quote_if_needed(&i.name, PatternSyntax::SqlPgq)),
        LabelExpr::Wildcard(_) => out.push('%'),
        LabelExpr::Not(inner) => {
            out.push('!');
            label_pgq(inner, out, true);
        }
        LabelExpr::And(items) | LabelExpr::Or(items) => {
            let sep = if matches!(expr, LabelExpr::And(_)) {
                " & "
            } else {
                " | "
            };
            if nested {
                out.push('(');
            }
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                label_pgq(item, out, true);
            }
            if nested {
                out.push(')');
            }
        }
    }
}

fn label_cypher(expr: &LabelExpr, out: &mut String) {
    match expr {
        LabelExpr::Label(i) => out.push_str(&quote_if_needed(&i.name, PatternSyntax::Cypher)),
        LabelExpr::Wildcard(_) => out.push('%'),
        LabelExpr::Not(inner) => {
            out.push('!');
            label_cypher(inner, out);
        }
        // `:A:B` for a plain conjunction of labels; `:A|B` for alternation.
        LabelExpr::And(items) if items.iter().all(|i| matches!(i, LabelExpr::Label(_))) => {
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(':');
                }
                label_cypher(item, out);
            }
        }
        LabelExpr::And(items) | LabelExpr::Or(items) => {
            let sep = if matches!(expr, LabelExpr::And(_)) {
                "&"
            } else {
                "|"
            };
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                let wrap = matches!(item, LabelExpr::And(_) | LabelExpr::Or(_));
                if wrap {
                    out.push('(');
                }
                label_cypher(item, out);
                if wrap {
                    out.push(')');
                }
            }
        }
    }
}

impl Renderer {
    fn pattern(&mut self, p: &GraphPattern) {
        for (i, path) in p.paths.iter().enumerate() {
            if i > 0 {
                self.out.push_str(match self.syntax {
                    PatternSyntax::SqlServerMatch => " AND ",
                    _ => ", ",
                });
            }
            self.path(path);
        }
        if let Some(w) = &p.where_clause {
            if self.syntax == PatternSyntax::SqlServerMatch {
                self.warnings.push(RenderWarning::PredicateDropped(w.span));
            } else {
                self.out.push_str(" WHERE ");
                self.out.push_str(w.text.trim());
            }
        }
    }

    fn path(&mut self, p: &PathPattern) {
        match self.syntax {
            PatternSyntax::SqlPgq => {
                if let Some(v) = &p.variable {
                    self.out.push_str(&quote_if_needed(&v.name, self.syntax));
                    self.out.push_str(" = ");
                }
                if let Some(s) = p.search {
                    self.out.push_str(&match s {
                        PathSearch::All => "ALL ".to_string(),
                        PathSearch::Any(1) => "ANY ".to_string(),
                        PathSearch::Any(k) => format!("ANY {k} "),
                        PathSearch::AnyShortest => "ANY SHORTEST ".to_string(),
                        PathSearch::AllShortest => "ALL SHORTEST ".to_string(),
                        PathSearch::ShortestK(k) => format!("SHORTEST {k} "),
                        PathSearch::ShortestKGroups(k) => format!("SHORTEST {k} GROUPS "),
                    });
                }
                if let Some(m) = p.mode {
                    self.out.push_str(match m {
                        PathMode::Walk => "WALK ",
                        PathMode::Trail => "TRAIL ",
                        PathMode::Acyclic => "ACYCLIC ",
                        PathMode::Simple => "SIMPLE ",
                    });
                }
                self.elements(&p.elements);
            }
            PatternSyntax::Cypher => {
                if let Some(v) = &p.variable {
                    self.out.push_str(&quote_if_needed(&v.name, self.syntax));
                    self.out.push_str(" = ");
                }
                let wrapper = match p.search {
                    Some(PathSearch::AnyShortest) => Some("shortestPath("),
                    Some(PathSearch::AllShortest) => Some("allShortestPaths("),
                    None | Some(PathSearch::All) => None,
                    Some(_) => {
                        self.warnings
                            .push(RenderWarning::SearchNotSupported(p.span));
                        None
                    }
                };
                if let Some(w) = wrapper {
                    self.out.push_str(w);
                }
                self.elements(&p.elements);
                if wrapper.is_some() {
                    self.out.push(')');
                }
            }
            PatternSyntax::SqlServerMatch => {
                let shortest = matches!(p.search, Some(PathSearch::AnyShortest));
                if p.search.is_some() && !shortest {
                    self.warnings
                        .push(RenderWarning::SearchNotSupported(p.span));
                }
                if shortest {
                    self.out.push_str("SHORTEST_PATH(");
                }
                self.elements_tsql(&p.elements, shortest);
                if shortest {
                    self.out.push(')');
                }
            }
        }
    }

    fn elements(&mut self, elements: &[PathElement]) {
        for e in elements {
            match e {
                PathElement::Vertex(v) => self.vertex(v),
                PathElement::Edge(ed) => self.edge(ed),
                PathElement::Group(g) => self.group(g),
            }
        }
    }

    fn group(&mut self, g: &GroupPattern) {
        let wrap = g.quantifier.is_some() || g.where_clause.is_some() || g.alternatives.len() > 1;
        if wrap {
            self.out.push('(');
        }
        for (i, alt) in g.alternatives.iter().enumerate() {
            if i > 0 {
                self.out.push_str(" | ");
            }
            self.elements(alt);
        }
        if let Some(w) = &g.where_clause {
            self.out.push_str(" WHERE ");
            self.out.push_str(w.text.trim());
        }
        if wrap {
            self.out.push(')');
        }
        if let Some(q) = g.quantifier {
            self.quantifier_braces(q);
        }
    }

    fn quantifier_braces(&mut self, q: Quantifier) {
        match (q.min, q.max) {
            (0, None) => self.out.push('*'),
            (1, None) => self.out.push('+'),
            (0, Some(1)) => self.out.push('?'),
            (n, Some(m)) if n == m => self.out.push_str(&format!("{{{n}}}")),
            (n, Some(m)) => self.out.push_str(&format!("{{{n},{m}}}")),
            (n, None) => self.out.push_str(&format!("{{{n},}}")),
        }
    }

    fn filler(&mut self, f: &ElementFiller) {
        let mut parts: Vec<String> = Vec::new();
        if let Some(v) = &f.variable {
            parts.push(quote_if_needed(&v.name, self.syntax));
        }
        let mut s = parts.join("");
        if let Some(expr) = f.label_expr() {
            match self.syntax {
                PatternSyntax::Cypher => {
                    s.push(':');
                    label_cypher(expr, &mut s);
                }
                _ => {
                    if !s.is_empty() {
                        s.push(' ');
                    }
                    s.push_str("IS ");
                    label_pgq(expr, &mut s, false);
                }
            }
        }
        match self.syntax {
            PatternSyntax::Cypher => {
                if !f.properties.is_empty() {
                    if !s.is_empty() {
                        s.push(' ');
                    }
                    s.push('{');
                    for (i, p) in f.properties.iter().enumerate() {
                        if i > 0 {
                            s.push_str(", ");
                        }
                        s.push_str(&quote_if_needed(&p.key.name, self.syntax));
                        s.push_str(": ");
                        s.push_str(p.value.text.trim());
                    }
                    s.push('}');
                }
                if let Some(w) = &f.where_clause {
                    if !s.is_empty() {
                        s.push(' ');
                    }
                    s.push_str("WHERE ");
                    s.push_str(w.text.trim());
                }
            }
            _ => {
                // Property maps become element WHERE conjuncts.
                let mut conds: Vec<String> = Vec::new();
                if let Some(var) = &f.variable {
                    for p in &f.properties {
                        conds.push(format!(
                            "{}.{} = {}",
                            quote_if_needed(&var.name, self.syntax),
                            quote_if_needed(&p.key.name, self.syntax),
                            p.value.text.trim()
                        ));
                    }
                }
                if let Some(w) = &f.where_clause {
                    conds.push(w.text.trim().to_string());
                }
                if !conds.is_empty() {
                    if !s.is_empty() {
                        s.push(' ');
                    }
                    s.push_str("WHERE ");
                    s.push_str(&conds.join(" AND "));
                }
            }
        }
        self.out.push_str(&s);
    }

    fn vertex(&mut self, v: &VertexPattern) {
        self.out.push('(');
        self.filler(&v.filler);
        self.out.push(')');
    }

    fn edge(&mut self, e: &EdgePattern) {
        let has_filler = e.filler.variable.is_some()
            || e.filler.label.is_some()
            || !e.filler.properties.is_empty()
            || e.filler.where_clause.is_some();
        let cypher = self.syntax == PatternSyntax::Cypher;
        let cypher_quant = cypher && e.quantifier.is_some();
        let full = e.full || has_filler || cypher_quant;
        let (open, close) = match (e.direction, cypher) {
            (EdgeDirection::Right, _) => ("-", "->"),
            (EdgeDirection::Left, _) => ("<-", "-"),
            (EdgeDirection::Any, true) | (EdgeDirection::Undirected, true) => ("-", "-"),
            (EdgeDirection::Any, false) => ("-", "-"),
            (EdgeDirection::Undirected, false) => ("~", "~"),
        };
        if !full {
            let abbrev = match (e.direction, cypher) {
                (EdgeDirection::Right, true) => "-->",
                (EdgeDirection::Left, true) => "<--",
                (_, true) => "--",
                (EdgeDirection::Right, false) => "->",
                (EdgeDirection::Left, false) => "<-",
                (EdgeDirection::Any, false) => "-",
                (EdgeDirection::Undirected, false) => "~",
            };
            self.out.push_str(abbrev);
        } else {
            self.out.push_str(open);
            self.out.push('[');
            self.filler(&e.filler);
            if cypher && let Some(q) = e.quantifier {
                self.out.push('*');
                match (q.min, q.max) {
                    (1, None) => {}
                    (n, Some(m)) if n == m => self.out.push_str(&n.to_string()),
                    (n, Some(m)) => self.out.push_str(&format!("{n}..{m}")),
                    (n, None) => self.out.push_str(&format!("{n}..")),
                }
            }
            self.out.push(']');
            self.out.push_str(close);
        }
        if !cypher && let Some(q) = e.quantifier {
            self.quantifier_braces(q);
        }
    }

    // ---- SQL Server ----------------------------------------------------

    fn tsql_alias(&mut self, f: &ElementFiller, span: Span) -> String {
        if f.label_expr().is_some_and(|l| {
            !matches!(l, LabelExpr::Label(_))
                || f.label.as_ref().map(|s| s.syntax) != Some(LabelSyntax::Implied)
        }) {
            self.warnings
                .push(RenderWarning::LabelExpressionDropped(span));
        }
        if f.where_clause.is_some() || !f.properties.is_empty() {
            self.warnings.push(RenderWarning::PredicateDropped(span));
        }
        match &f.variable {
            Some(v) => quote_if_needed(&v.name, PatternSyntax::SqlServerMatch),
            None => {
                self.warnings.push(RenderWarning::MissingVariable(span));
                "_".to_string()
            }
        }
    }

    fn tsql_edge(&mut self, e: &EdgePattern) {
        let alias = self.tsql_alias(&e.filler, e.span);
        match e.direction {
            EdgeDirection::Left => self.out.push_str(&format!("<-({alias})-")),
            EdgeDirection::Right => self.out.push_str(&format!("-({alias})->")),
            _ => {
                self.warnings
                    .push(RenderWarning::DirectionNotSupported(e.span));
                self.out.push_str(&format!("-({alias})->"));
            }
        }
        if e.quantifier.is_some() {
            self.warnings
                .push(RenderWarning::QuantifierNotSupported(e.span));
        }
    }

    fn elements_tsql(&mut self, elements: &[PathElement], in_shortest: bool) {
        for e in elements {
            match e {
                PathElement::Vertex(v) => {
                    let alias = self.tsql_alias(&v.filler, v.span);
                    self.out.push_str(&alias);
                }
                PathElement::Edge(ed) => self.tsql_edge(ed),
                PathElement::Group(g) => {
                    let ok = in_shortest && g.alternatives.len() == 1 && g.quantifier.is_some();
                    if !ok {
                        self.warnings
                            .push(RenderWarning::QuantifierNotSupported(g.span));
                    }
                    self.out.push('(');
                    if let Some(alt) = g.alternatives.first() {
                        self.elements_tsql(alt, false);
                    }
                    self.out.push(')');
                    if let Some(q) = g.quantifier {
                        match (q.min, q.max) {
                            (_, None) => self.out.push('+'),
                            (n, Some(m)) => self.out.push_str(&format!("{{{n},{m}}}")),
                        }
                    }
                }
            }
        }
    }
}
