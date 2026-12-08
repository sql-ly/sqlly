//! SQL Server `MATCH` front-end.
//!
//! SQL Server writes patterns with bare table aliases and parenthesised
//! edge aliases: `MATCH(p1-(f)->p2 AND p2-(l)->c)`, arbitrary-length
//! `SHORTEST_PATH(p1(-(f)->p2)+)` and `LAST_NODE(p2)` (2019+). Labels are
//! not written in the pattern: an alias's label is its table from the FROM
//! clause, which the caller passes as `aliases` (`[("p1", "Person"), …]`).
//!
//! Output is the shared [`GraphPattern`]: each `AND`-separated chain is one
//! [`PathPattern`]; `SHORTEST_PATH` becomes `PathSearch::AnyShortest` with a
//! quantified [`GroupPattern`]; `LAST_NODE(x)` is a vertex with variable `x`.

use super::super::dialect::PatternSyntax;
use super::ast::*;
use super::lexer::{Tok, TokKind, ident_name, lex};
use super::parser::{MAX_NESTING, PatternError, PatternErrorKind, PatternParse, lex_issue_errors};

/// Parse a SQL Server MATCH predicate. `text` may be the whole
/// `MATCH(…)` call or just its body. `aliases` maps FROM-clause aliases
/// (case-insensitive) to table names; when it is empty no labels are
/// attached and no alias is reported unknown.
pub fn parse_sqlserver_match(text: &str, aliases: &[(&str, &str)]) -> PatternParse {
    let lexed = lex(text, PatternSyntax::SqlServerMatch);
    let mut p = MatchParser {
        text,
        toks: lexed.tokens,
        pos: 0,
        errors: lex_issue_errors(&lexed.issues),
        aliases,
        depth: 0,
    };
    p.run()
}

struct MatchParser<'t, 'a> {
    text: &'t str,
    toks: Vec<Tok>,
    pos: usize,
    errors: Vec<PatternError>,
    aliases: &'a [(&'a str, &'a str)],
    depth: u32,
}

impl MatchParser<'_, '_> {
    fn kind(&self) -> Option<TokKind> {
        self.toks.get(self.pos).map(|t| t.kind)
    }

    fn kind_at(&self, k: usize) -> Option<TokKind> {
        self.toks.get(self.pos + k).map(|t| t.kind)
    }

    fn at(&self, kind: TokKind) -> bool {
        self.kind() == Some(kind)
    }

    fn eat(&mut self, kind: TokKind) -> Option<Tok> {
        if self.at(kind) {
            let t = self.toks.get(self.pos).copied();
            self.pos += 1;
            t
        } else {
            None
        }
    }

    fn at_word(&self, word: &str) -> bool {
        match self.toks.get(self.pos) {
            Some(t) if t.kind == (TokKind::Ident { quoted: false }) => {
                t.span.slice(self.text).eq_ignore_ascii_case(word)
            }
            _ => false,
        }
    }

    fn here(&self) -> usize {
        self.toks
            .get(self.pos)
            .map(|t| t.span.start)
            .unwrap_or(self.text.len())
    }

    fn prev_end(&self) -> usize {
        self.pos
            .checked_sub(1)
            .and_then(|i| self.toks.get(i))
            .map(|t| t.span.end)
            .unwrap_or(0)
    }

    fn error(&mut self, kind: PatternErrorKind, span: Span) {
        self.errors.push(PatternError { kind, span });
    }

    fn error_here(&mut self, kind: PatternErrorKind) {
        let span = self
            .toks
            .get(self.pos)
            .map(|t| t.span)
            .unwrap_or(Span::new(self.text.len(), self.text.len()));
        self.error(kind, span);
    }

    fn ident(&self, t: Tok) -> Ident {
        let quoted = matches!(t.kind, TokKind::Ident { quoted: true });
        Ident {
            name: ident_name(t.span.slice(self.text), quoted),
            quoted,
            span: t.span,
        }
    }

    fn label_for(&mut self, alias: &Ident) -> Option<LabelSlot> {
        if self.aliases.is_empty() {
            return None;
        }
        match self
            .aliases
            .iter()
            .find(|(a, _)| a.eq_ignore_ascii_case(&alias.name))
        {
            Some((_, table)) => Some(LabelSlot {
                syntax: LabelSyntax::Implied,
                expr: Some(LabelExpr::Label(Ident {
                    name: (*table).to_string(),
                    quoted: false,
                    span: alias.span,
                })),
                span: alias.span,
            }),
            None => {
                self.error(PatternErrorKind::UnknownAlias, alias.span);
                None
            }
        }
    }

    fn run(&mut self) -> PatternParse {
        // Optional `MATCH (` wrapper.
        let mut wrapped = false;
        if self.at_word("match") && self.kind_at(1) == Some(TokKind::LParen) {
            self.pos += 2;
            wrapped = true;
        }
        let start = self.here();
        let mut pattern = GraphPattern::default();
        loop {
            if self.kind().is_none() || self.at(TokKind::RParen) {
                break;
            }
            let before = self.pos;
            if let Some(path) = self.parse_predicate() {
                pattern.paths.push(path);
            }
            if self.at_word("and") {
                self.pos += 1;
                continue;
            }
            if self.kind().is_none() || self.at(TokKind::RParen) {
                break;
            }
            self.error_here(PatternErrorKind::UnexpectedToken);
            while self.kind().is_some() && !self.at_word("and") && !self.at(TokKind::RParen) {
                self.pos += 1;
            }
            if self.at_word("and") {
                self.pos += 1;
            }
            if self.pos == before {
                self.pos += 1;
            }
        }
        if pattern.paths.is_empty() {
            let at = self.here();
            self.error(PatternErrorKind::EmptyPattern, Span::new(start, at));
        }
        pattern.span = Span::new(start, self.prev_end().max(start));
        if wrapped && self.eat(TokKind::RParen).is_none() {
            self.error_here(PatternErrorKind::Expected(")"));
        }
        PatternParse {
            pattern,
            errors: std::mem::take(&mut self.errors),
            end: self.here(),
        }
    }

    /// One AND operand: a chain, a SHORTEST_PATH(...) call, or either in
    /// redundant parentheses.
    fn parse_predicate(&mut self) -> Option<PathPattern> {
        if self.at(TokKind::LParen) {
            if self.depth >= MAX_NESTING {
                self.error_here(PatternErrorKind::NestingTooDeep);
                self.pos = self.toks.len();
                return None;
            }
            let open = self.eat(TokKind::LParen)?;
            self.depth += 1;
            let inner = self.parse_predicate();
            self.depth -= 1;
            if self.eat(TokKind::RParen).is_none() {
                self.error(
                    PatternErrorKind::Expected(")"),
                    Span::new(open.span.start, self.prev_end()),
                );
            }
            return inner;
        }
        let start = self.here();
        if self.at_word("shortest_path") && self.kind_at(1) == Some(TokKind::LParen) {
            self.pos += 2;
            let elements = self.parse_shortest_body();
            if self.eat(TokKind::RParen).is_none() {
                self.error(
                    PatternErrorKind::Expected(")"),
                    Span::new(start, self.prev_end()),
                );
            }
            // A chain may continue after the call: `SHORTEST_PATH(…)-(x)->y`
            // is not legal T-SQL, so stop here.
            return Some(PathPattern {
                variable: None,
                search: Some(PathSearch::AnyShortest),
                mode: None,
                elements,
                span: Span::new(start, self.prev_end()),
            });
        }
        let elements = self.parse_chain();
        if elements.is_empty() {
            return None;
        }
        Some(PathPattern {
            variable: None,
            search: None,
            mode: None,
            elements,
            span: Span::new(start, self.prev_end()),
        })
    }

    /// `node (edge node)*`.
    fn parse_chain(&mut self) -> Vec<PathElement> {
        let mut out = Vec::new();
        match self.parse_node() {
            Some(v) => out.push(PathElement::Vertex(v)),
            None => return out,
        }
        while matches!(self.kind(), Some(TokKind::Minus | TokKind::Lt)) {
            let before = self.pos;
            match self.parse_edge() {
                Some(e) => out.push(PathElement::Edge(e)),
                None => {
                    if self.pos == before {
                        self.pos += 1;
                    }
                    break;
                }
            }
            match self.parse_node() {
                Some(v) => out.push(PathElement::Vertex(v)),
                None => {
                    self.error_here(PatternErrorKind::Expected("node alias"));
                    break;
                }
            }
        }
        out
    }

    /// `alias` or `LAST_NODE(alias)`.
    fn parse_node(&mut self) -> Option<VertexPattern> {
        let start = self.here();
        if self.at_word("last_node") && self.kind_at(1) == Some(TokKind::LParen) {
            self.pos += 2;
            let t = self.eat_ident();
            if self.eat(TokKind::RParen).is_none() {
                self.error(
                    PatternErrorKind::Expected(")"),
                    Span::new(start, self.prev_end()),
                );
            }
            let ident = t.map(|t| self.ident(t))?;
            let label = self.label_for(&ident);
            return Some(VertexPattern {
                filler: ElementFiller {
                    inner_span: ident.span,
                    variable: Some(ident),
                    label,
                    ..ElementFiller::default()
                },
                span: Span::new(start, self.prev_end()),
            });
        }
        if self.at_word("and") {
            return None;
        }
        let t = self.eat_ident()?;
        let ident = self.ident(t);
        let label = self.label_for(&ident);
        Some(VertexPattern {
            filler: ElementFiller {
                inner_span: ident.span,
                variable: Some(ident),
                label,
                ..ElementFiller::default()
            },
            span: t.span,
        })
    }

    fn eat_ident(&mut self) -> Option<Tok> {
        match self.kind() {
            Some(TokKind::Ident { .. }) => {
                let t = self.toks.get(self.pos).copied();
                self.pos += 1;
                t
            }
            _ => None,
        }
    }

    /// `-(e)->` (right) or `<-(e)-` (left).
    fn parse_edge(&mut self) -> Option<EdgePattern> {
        let start = self.here();
        let left = self.eat(TokKind::Lt).is_some();
        if self.eat(TokKind::Minus).is_none() {
            self.error(
                PatternErrorKind::BadArrow,
                Span::new(start, self.prev_end()),
            );
            return None;
        }
        let Some(open) = self.eat(TokKind::LParen) else {
            self.error(
                PatternErrorKind::BadArrow,
                Span::new(start, self.prev_end()),
            );
            return None;
        };
        let var = self.eat_ident().map(|t| self.ident(t));
        if var.is_none() {
            self.error_here(PatternErrorKind::Expected("edge alias"));
        }
        if self.eat(TokKind::RParen).is_none() {
            self.error(
                PatternErrorKind::UnclosedEdge,
                Span::new(start, self.prev_end()),
            );
        }
        let inner_span = Span::new(open.span.end, self.prev_end().max(open.span.end));
        if self.eat(TokKind::Minus).is_none() {
            self.error_here(PatternErrorKind::Expected("-"));
        }
        let right = self.eat(TokKind::Gt).is_some();
        let direction = match (left, right) {
            (false, true) => EdgeDirection::Right,
            (true, false) => EdgeDirection::Left,
            _ => {
                self.error(
                    PatternErrorKind::BadArrow,
                    Span::new(start, self.prev_end()),
                );
                EdgeDirection::Any
            }
        };
        let label = var.as_ref().and_then(|v| self.label_for(v));
        Some(EdgePattern {
            filler: ElementFiller {
                variable: var,
                label,
                inner_span,
                ..ElementFiller::default()
            },
            direction,
            full: true,
            quantifier: None,
            span: Span::new(start, self.prev_end()),
        })
    }

    /// Body of SHORTEST_PATH: `a(-(e)->b)+`, `a(-(e)->b){1,3}` or the
    /// right-anchored `(a<-(e)-)+b`.
    fn parse_shortest_body(&mut self) -> Vec<PathElement> {
        let mut out = Vec::new();
        if let Some(v) = self.parse_node() {
            out.push(PathElement::Vertex(v));
            if let Some(g) = self.parse_quantified_group(true) {
                out.push(PathElement::Group(g));
            }
        } else if self.at(TokKind::LParen) {
            if let Some(g) = self.parse_quantified_group(false) {
                out.push(PathElement::Group(g));
            }
            if let Some(v) = self.parse_node() {
                out.push(PathElement::Vertex(v));
            }
        } else {
            self.error_here(PatternErrorKind::Expected("node alias"));
        }
        out
    }

    /// `( edge node )quant` when `edge_first`, else `( node edge )quant`.
    fn parse_quantified_group(&mut self, edge_first: bool) -> Option<GroupPattern> {
        let open = self.eat(TokKind::LParen)?;
        let mut inner = Vec::new();
        if edge_first {
            if let Some(e) = self.parse_edge() {
                inner.push(PathElement::Edge(e));
            }
            if let Some(v) = self.parse_node() {
                inner.push(PathElement::Vertex(v));
            }
        } else {
            if let Some(v) = self.parse_node() {
                inner.push(PathElement::Vertex(v));
            }
            if let Some(e) = self.parse_edge() {
                inner.push(PathElement::Edge(e));
            }
        }
        if self.eat(TokKind::RParen).is_none() {
            self.error(
                PatternErrorKind::UnclosedGroup,
                Span::new(open.span.start, self.prev_end()),
            );
        }
        let quantifier = self.parse_quantifier();
        if quantifier.is_none() {
            self.error_here(PatternErrorKind::Expected("+ or {1,n}"));
        }
        Some(GroupPattern {
            alternatives: vec![inner],
            where_clause: None,
            quantifier,
            span: Span::new(open.span.start, self.prev_end()),
        })
    }

    fn parse_number(&mut self) -> Option<u32> {
        let t = self.eat(TokKind::Number)?;
        match t.span.slice(self.text).parse::<u32>() {
            Ok(n) => Some(n),
            Err(_) => {
                self.error(PatternErrorKind::BadQuantifier, t.span);
                Some(u32::MAX)
            }
        }
    }

    /// `+` or `{lo,hi}` (SQL Server requires both bounds in braces).
    fn parse_quantifier(&mut self) -> Option<Quantifier> {
        let start = self.here();
        if self.eat(TokKind::Plus).is_some() {
            return Some(Quantifier {
                min: 1,
                max: None,
                span: Span::new(start, self.prev_end()),
            });
        }
        self.eat(TokKind::LBrace)?;
        let lo = self.parse_number().unwrap_or(1);
        let hi = if self.eat(TokKind::Comma).is_some() {
            self.parse_number()
        } else {
            Some(lo)
        };
        if self.eat(TokKind::RBrace).is_none() {
            self.error_here(PatternErrorKind::Expected("}"));
        }
        let span = Span::new(start, self.prev_end());
        if hi.is_none() || hi.is_some_and(|h| h < lo) {
            self.error(PatternErrorKind::BadQuantifier, span);
        }
        Some(Quantifier {
            min: lo,
            max: hi,
            span,
        })
    }
}
