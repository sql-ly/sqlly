//! SQL/PGQ and Cypher path-pattern parser. Both syntaxes share one grammar
//! with a few switches (Cypher's `--` edges, `*1..3` inside edge brackets,
//! `{k: v}` property maps, `shortestPath(…)`); SQL/PGQ additionally accepts
//! `:` labels because DuckPGQ and PostgreSQL 19 do.
//!
//! The parser is error-tolerant: it always returns a pattern (possibly
//! partial) plus the problems it found, never panics, always advances, and
//! caps nesting so `((((…` cannot overflow the stack. IntelliSense runs it on
//! every keystroke, so it is a single pass over a token vector.

use super::super::dialect::PatternSyntax;
use super::ast::*;
use super::lexer::{LexIssue, Tok, TokKind, ident_name, lex};
use serde::Serialize;

/// Deepest group/label nesting accepted before the parser gives up on the
/// rest of the input.
pub const MAX_NESTING: u32 = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PatternErrorKind {
    /// A specific token was required (`")"`, `"]"`, `"->"` …).
    Expected(&'static str),
    UnexpectedToken,
    UnclosedVertex,
    UnclosedEdge,
    UnclosedGroup,
    BadArrow,
    EmptyPattern,
    BadQuantifier,
    NestingTooDeep,
    UnterminatedString,
    UnterminatedComment,
    /// SQL Server: a MATCH alias that is not in the FROM clause.
    UnknownAlias,
}

impl PatternErrorKind {
    /// Stable key for i18n lookups (`graph.pattern.error.<key>`).
    pub fn key(self) -> &'static str {
        match self {
            PatternErrorKind::Expected(_) => "expected",
            PatternErrorKind::UnexpectedToken => "unexpected_token",
            PatternErrorKind::UnclosedVertex => "unclosed_vertex",
            PatternErrorKind::UnclosedEdge => "unclosed_edge",
            PatternErrorKind::UnclosedGroup => "unclosed_group",
            PatternErrorKind::BadArrow => "bad_arrow",
            PatternErrorKind::EmptyPattern => "empty_pattern",
            PatternErrorKind::BadQuantifier => "bad_quantifier",
            PatternErrorKind::NestingTooDeep => "nesting_too_deep",
            PatternErrorKind::UnterminatedString => "unterminated_string",
            PatternErrorKind::UnterminatedComment => "unterminated_comment",
            PatternErrorKind::UnknownAlias => "unknown_alias",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PatternError {
    pub kind: PatternErrorKind,
    pub span: Span,
}

/// Parser output: the (possibly partial) pattern, the errors, and the byte
/// offset where the pattern ended (the start of the first token the parser
/// did not consume, e.g. `COLUMNS` or `RETURN`, or the text length).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatternParse {
    pub pattern: GraphPattern,
    pub errors: Vec<PatternError>,
    pub end: usize,
}

impl PatternParse {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Parse a SQL/PGQ pattern (`(a IS Person)-[e IS Knows]->(b) WHERE …`), as
/// written after `MATCH` inside `GRAPH_TABLE`.
pub fn parse_pgq_pattern(text: &str) -> PatternParse {
    Parser::new(text, PatternSyntax::SqlPgq).run()
}

/// Parse a Cypher pattern (`(a:Person)-[:KNOWS*1..3]->(b) WHERE …`), as
/// written after `MATCH`. Stops before `RETURN`, `WITH`, etc.
pub fn parse_cypher_pattern(text: &str) -> PatternParse {
    Parser::new(text, PatternSyntax::Cypher).run()
}

/// Parse in the given syntax. SQL Server patterns parse without alias
/// resolution here; use
/// [`super::sqlserver::parse_sqlserver_match`] to attach table labels.
pub fn parse_pattern(text: &str, syntax: PatternSyntax) -> PatternParse {
    match syntax {
        PatternSyntax::SqlServerMatch => super::sqlserver::parse_sqlserver_match(text, &[]),
        _ => Parser::new(text, syntax).run(),
    }
}

/// Words that end a pattern at top level.
const STOP_WORDS: &[&str] = &[
    "columns", "return", "with", "order", "limit", "skip", "unwind", "optional", "match", "create",
    "merge", "delete", "detach", "set", "remove", "one", "keep", "union", "call", "yield",
];

pub(crate) fn lex_issue_errors(issues: &[LexIssue]) -> Vec<PatternError> {
    issues
        .iter()
        .map(|i| match i {
            LexIssue::UnterminatedString(s) => PatternError {
                kind: PatternErrorKind::UnterminatedString,
                span: *s,
            },
            LexIssue::UnterminatedComment(s) => PatternError {
                kind: PatternErrorKind::UnterminatedComment,
                span: *s,
            },
        })
        .collect()
}

struct Parser<'t> {
    text: &'t str,
    toks: Vec<Tok>,
    pos: usize,
    syntax: PatternSyntax,
    errors: Vec<PatternError>,
    depth: u32,
    aborted: bool,
}

impl<'t> Parser<'t> {
    fn new(text: &'t str, syntax: PatternSyntax) -> Self {
        let lexed = lex(text, syntax);
        Self {
            text,
            toks: lexed.tokens,
            pos: 0,
            syntax,
            errors: lex_issue_errors(&lexed.issues),
            depth: 0,
            aborted: false,
        }
    }

    // ---- token helpers -------------------------------------------------

    fn peek(&self) -> Option<Tok> {
        self.toks.get(self.pos).copied()
    }

    fn peek_at(&self, k: usize) -> Option<Tok> {
        self.toks.get(self.pos + k).copied()
    }

    fn kind(&self) -> Option<TokKind> {
        self.peek().map(|t| t.kind)
    }

    fn kind_at(&self, k: usize) -> Option<TokKind> {
        self.peek_at(k).map(|t| t.kind)
    }

    fn at(&self, kind: TokKind) -> bool {
        self.kind() == Some(kind)
    }

    fn eat(&mut self, kind: TokKind) -> Option<Tok> {
        if self.at(kind) {
            let t = self.peek();
            self.pos += 1;
            t
        } else {
            None
        }
    }

    fn text_of(&self, t: Tok) -> &'t str {
        t.span.slice(self.text)
    }

    fn word_at(&self, k: usize, word: &str) -> bool {
        match self.peek_at(k) {
            Some(t) if t.kind == (TokKind::Ident { quoted: false }) => {
                self.text_of(t).eq_ignore_ascii_case(word)
            }
            _ => false,
        }
    }

    fn at_word(&self, word: &str) -> bool {
        self.word_at(0, word)
    }

    fn eat_word(&mut self, word: &str) -> Option<Tok> {
        if self.at_word(word) {
            let t = self.peek();
            self.pos += 1;
            t
        } else {
            None
        }
    }

    fn at_stop_word(&self) -> bool {
        STOP_WORDS.iter().any(|w| self.at_word(w))
    }

    /// End of the last consumed token (or 0).
    fn prev_end(&self) -> usize {
        self.pos
            .checked_sub(1)
            .and_then(|i| self.toks.get(i))
            .map(|t| t.span.end)
            .unwrap_or(0)
    }

    fn here(&self) -> usize {
        self.peek().map(|t| t.span.start).unwrap_or(self.text.len())
    }

    fn error(&mut self, kind: PatternErrorKind, span: Span) {
        self.errors.push(PatternError { kind, span });
    }

    fn error_here(&mut self, kind: PatternErrorKind) {
        let span = self
            .peek()
            .map(|t| t.span)
            .unwrap_or(Span::new(self.text.len(), self.text.len()));
        self.error(kind, span);
    }

    fn ident(&self, t: Tok) -> Ident {
        let quoted = matches!(t.kind, TokKind::Ident { quoted: true });
        Ident {
            name: ident_name(self.text_of(t), quoted),
            quoted,
            span: t.span,
        }
    }

    fn is_ident(kind: Option<TokKind>) -> bool {
        matches!(kind, Some(TokKind::Ident { .. }))
    }

    fn enter(&mut self) -> bool {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            if !self.aborted {
                self.error_here(PatternErrorKind::NestingTooDeep);
            }
            self.aborted = true;
            self.pos = self.toks.len();
            false
        } else {
            true
        }
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    // ---- grammar -------------------------------------------------------

    fn run(mut self) -> PatternParse {
        let start = self.here();
        let mut pattern = GraphPattern::default();
        loop {
            if self.peek().is_none() || self.at_stop_word() || self.at_word("where") {
                break;
            }
            if self.at(TokKind::RParen) {
                break;
            }
            let before = self.pos;
            if let Some(path) = self.parse_path() {
                pattern.paths.push(path);
            }
            if self.eat(TokKind::Comma).is_some() {
                continue;
            }
            if self.peek().is_none()
                || self.at_stop_word()
                || self.at_word("where")
                || self.at(TokKind::RParen)
            {
                break;
            }
            // Garbage between paths: report once, skip to a comma or a stop.
            self.error_here(PatternErrorKind::UnexpectedToken);
            while self.peek().is_some()
                && !self.at(TokKind::Comma)
                && !self.at_stop_word()
                && !self.at_word("where")
            {
                self.pos += 1;
            }
            self.eat(TokKind::Comma);
            if self.pos == before {
                self.pos += 1;
            }
        }
        if pattern.paths.is_empty() && !self.aborted {
            let at = self.here();
            self.error(PatternErrorKind::EmptyPattern, Span::new(start, at));
        }
        if self.eat_word("where").is_some() {
            pattern.where_clause = Some(
                self.capture(|p, depth| depth == 0 && (p.at_stop_word() || p.at(TokKind::RParen))),
            );
        }
        let end = self.here();
        pattern.span = Span::new(start.min(end), self.prev_end().max(start));
        PatternParse {
            pattern,
            errors: self.errors,
            end,
        }
    }

    fn parse_path(&mut self) -> Option<PathPattern> {
        let start = self.here();
        let mut variable = None;
        if Self::is_ident(self.kind())
            && self.kind_at(1) == Some(TokKind::Eq)
            && let Some(t) = self.peek()
        {
            variable = Some(self.ident(t));
            self.pos += 2;
        }
        let mut search = self.parse_search_prefix();
        let mode = self.parse_path_mode();

        // Cypher shortestPath(…) / allShortestPaths(…).
        let wrapper =
            if self.syntax == PatternSyntax::Cypher && self.kind_at(1) == Some(TokKind::LParen) {
                if self.at_word("shortestPath") {
                    Some(PathSearch::AnyShortest)
                } else if self.at_word("allShortestPaths") {
                    Some(PathSearch::AllShortest)
                } else {
                    None
                }
            } else {
                None
            };
        let elements = if let Some(kind) = wrapper {
            search = Some(kind);
            self.pos += 1;
            let open = self.eat(TokKind::LParen);
            let elements = self.parse_alternation();
            if self.eat(TokKind::RParen).is_none()
                && let Some(open) = open
            {
                self.error(
                    PatternErrorKind::Expected(")"),
                    Span::new(open.span.start, self.prev_end()),
                );
            }
            elements
        } else {
            self.parse_alternation()
        };
        if elements.is_empty() {
            if variable.is_none() && search.is_none() {
                return None;
            }
            self.error_here(PatternErrorKind::Expected("path"));
        }
        Some(PathPattern {
            variable,
            search,
            mode,
            elements,
            span: Span::new(start, self.prev_end()),
        })
    }

    fn parse_number(&mut self) -> Option<u32> {
        let t = self.eat(TokKind::Number)?;
        match self.text_of(t).parse::<u32>() {
            Ok(n) => Some(n),
            Err(_) => {
                self.error(PatternErrorKind::BadQuantifier, t.span);
                Some(u32::MAX)
            }
        }
    }

    fn parse_search_prefix(&mut self) -> Option<PathSearch> {
        if self.syntax == PatternSyntax::Cypher {
            return None;
        }
        if self.eat_word("any").is_some() {
            if self.eat_word("shortest").is_some() {
                return Some(PathSearch::AnyShortest);
            }
            let k = self.parse_number().unwrap_or(1);
            return Some(PathSearch::Any(k));
        }
        if self.at_word("all") && !self.word_at(1, "shortest") {
            self.pos += 1;
            return Some(PathSearch::All);
        }
        if self.eat_word("all").is_some() {
            self.eat_word("shortest");
            return Some(PathSearch::AllShortest);
        }
        if self.eat_word("shortest").is_some() {
            let k = self.parse_number().unwrap_or(1);
            if self.eat_word("group").is_some() || self.eat_word("groups").is_some() {
                return Some(PathSearch::ShortestKGroups(k));
            }
            return Some(PathSearch::ShortestK(k));
        }
        None
    }

    fn parse_path_mode(&mut self) -> Option<PathMode> {
        if self.syntax == PatternSyntax::Cypher {
            return None;
        }
        let mode = if self.eat_word("walk").is_some() {
            Some(PathMode::Walk)
        } else if self.eat_word("trail").is_some() {
            Some(PathMode::Trail)
        } else if self.eat_word("acyclic").is_some() {
            Some(PathMode::Acyclic)
        } else if self.eat_word("simple").is_some() {
            Some(PathMode::Simple)
        } else {
            None
        };
        if self.eat_word("path").is_none() {
            self.eat_word("paths");
        }
        mode
    }

    /// `concat ( '|' concat )*`; `|+|` (multiset alternation) is accepted
    /// as plain alternation.
    fn parse_alternation(&mut self) -> Vec<PathElement> {
        let start = self.here();
        let first = self.parse_concat();
        if !self.at(TokKind::Pipe) {
            return first;
        }
        if first.is_empty() {
            self.error_here(PatternErrorKind::Expected("path"));
        }
        let mut alternatives = vec![first];
        while let Some(pipe) = self.eat(TokKind::Pipe) {
            if self.at(TokKind::Plus) && self.kind_at(1) == Some(TokKind::Pipe) {
                self.pos += 2;
            }
            let alt = self.parse_concat();
            if alt.is_empty() {
                self.error(PatternErrorKind::Expected("path"), pipe.span);
            }
            alternatives.push(alt);
        }
        vec![PathElement::Group(GroupPattern {
            alternatives,
            where_clause: None,
            quantifier: None,
            span: Span::new(start, self.prev_end()),
        })]
    }

    fn parse_concat(&mut self) -> Vec<PathElement> {
        let mut out = Vec::new();
        loop {
            if self.aborted {
                break;
            }
            match self.kind() {
                Some(TokKind::LParen) => {
                    let is_group = self.kind_at(1) == Some(TokKind::LParen)
                        || (Self::is_ident(self.kind_at(1))
                            && self.kind_at(2) == Some(TokKind::Eq));
                    if is_group {
                        if let Some(g) = self.parse_group() {
                            out.push(PathElement::Group(g));
                        }
                    } else {
                        out.push(PathElement::Vertex(self.parse_vertex()));
                    }
                }
                Some(TokKind::Minus) | Some(TokKind::Lt) | Some(TokKind::Tilde) => {
                    let before = self.pos;
                    match self.parse_edge() {
                        Some(e) => out.push(PathElement::Edge(e)),
                        None => {
                            if self.pos == before {
                                self.pos += 1;
                            }
                        }
                    }
                }
                _ => break,
            }
        }
        out
    }

    fn parse_group(&mut self) -> Option<GroupPattern> {
        let open = self.eat(TokKind::LParen)?;
        if !self.enter() {
            return None;
        }
        // `(p = …)` inside a group: keep the path variable on the group's
        // inner path by ignoring it (rare; the variable is still declared).
        if Self::is_ident(self.kind()) && self.kind_at(1) == Some(TokKind::Eq) {
            self.pos += 2;
        }
        let inner = self.parse_alternation();
        let alternatives = match inner.as_slice() {
            [PathElement::Group(g)] if g.quantifier.is_none() && g.where_clause.is_none() => {
                g.alternatives.clone()
            }
            _ => vec![inner],
        };
        let mut where_clause = None;
        if self.eat_word("where").is_some() {
            where_clause = Some(self.capture(|p, depth| depth == 0 && p.at(TokKind::RParen)));
        }
        if self.eat(TokKind::RParen).is_none() {
            self.error(
                PatternErrorKind::UnclosedGroup,
                Span::new(open.span.start, self.prev_end()),
            );
        }
        self.leave();
        let quantifier = self.parse_quantifier();
        Some(GroupPattern {
            alternatives,
            where_clause,
            quantifier,
            span: Span::new(open.span.start, self.prev_end()),
        })
    }

    fn parse_vertex(&mut self) -> VertexPattern {
        let open = self
            .eat(TokKind::LParen)
            .map(|t| t.span)
            .unwrap_or_default();
        let filler = self.parse_filler(TokKind::RParen, open.end, None);
        if self.eat(TokKind::RParen).is_none() {
            self.error(
                PatternErrorKind::UnclosedVertex,
                Span::new(open.start, self.prev_end()),
            );
        }
        VertexPattern {
            filler,
            span: Span::new(open.start, self.prev_end()),
        }
    }

    /// Element interior up to (not including) `close`. For Cypher edges,
    /// `edge_quant` receives a `*min..max` found inside the brackets.
    fn parse_filler(
        &mut self,
        close: TokKind,
        inner_start: usize,
        mut edge_quant: Option<&mut Option<Quantifier>>,
    ) -> ElementFiller {
        let mut f = ElementFiller::default();
        if Self::is_ident(self.kind())
            && !self.at_word("is")
            && !self.at_word("where")
            && let Some(t) = self.peek()
        {
            f.variable = Some(self.ident(t));
            self.pos += 1;
        }
        if let Some(is) = self.eat_word("is") {
            let expr = self.parse_label_or(false);
            f.label = Some(LabelSlot {
                syntax: LabelSyntax::Is,
                expr,
                span: Span::new(is.span.start, self.prev_end()),
            });
        } else if let Some(colon) = self.eat(TokKind::Colon) {
            let expr = self.parse_label_or(true);
            f.label = Some(LabelSlot {
                syntax: LabelSyntax::Colon,
                expr,
                span: Span::new(colon.span.start, self.prev_end()),
            });
        }
        if let Some(slot) = edge_quant.as_deref_mut()
            && self.at(TokKind::Star)
        {
            *slot = self.parse_cypher_range();
        }
        if self.at(TokKind::LBrace) {
            f.properties = self.parse_property_map();
        }
        if let Some(slot) = edge_quant
            && slot.is_none()
            && self.at(TokKind::Star)
        {
            *slot = self.parse_cypher_range();
        }
        if self.eat_word("where").is_some() {
            f.where_clause = Some(self.capture(|p, depth| depth == 0 && p.at(close)));
        }
        // Anything else before the close is unexpected; skip it.
        let mut reported = false;
        while let Some(k) = self.kind() {
            if k == close
                || k == TokKind::LParen && close == TokKind::RBracket
                || (close == TokKind::RParen
                    && matches!(k, TokKind::Minus | TokKind::Lt | TokKind::Comma))
            {
                break;
            }
            if !reported {
                self.error_here(PatternErrorKind::UnexpectedToken);
                reported = true;
            }
            if k == TokKind::RParen || k == TokKind::RBracket {
                break;
            }
            self.pos += 1;
        }
        f.inner_span = Span::new(inner_start, self.here().max(inner_start));
        f
    }

    /// `or := and ('|' ':'? and)*`, `and := unary (('&' | ':') unary)*`,
    /// `unary := '!' unary | '%' | ident | '(' or ')'`. `colon` enables the
    /// Cypher `:A:B` / `:A|:B` spellings.
    fn parse_label_or(&mut self, colon: bool) -> Option<LabelExpr> {
        let first = self.parse_label_and(colon)?;
        if !self.at(TokKind::Pipe) {
            return Some(first);
        }
        let mut items = vec![first];
        while self.at(TokKind::Pipe) && !self.pipe_is_path_alternation() {
            self.pos += 1;
            if colon {
                self.eat(TokKind::Colon);
            }
            match self.parse_label_and(colon) {
                Some(e) => items.push(e),
                None => {
                    self.error_here(PatternErrorKind::Expected("label"));
                    break;
                }
            }
        }
        Some(if items.len() == 1 {
            items.remove(0)
        } else {
            LabelExpr::Or(items)
        })
    }

    /// Inside an element `|` is always label alternation; this hook exists
    /// so a future caller can parse label expressions at path level.
    fn pipe_is_path_alternation(&self) -> bool {
        false
    }

    fn parse_label_and(&mut self, colon: bool) -> Option<LabelExpr> {
        let first = self.parse_label_unary(colon)?;
        let mut items = vec![first];
        loop {
            let joined = self.at(TokKind::Amp)
                || (colon && self.at(TokKind::Colon) && Self::is_ident(self.kind_at(1)));
            if !joined {
                break;
            }
            self.pos += 1;
            match self.parse_label_unary(colon) {
                Some(e) => items.push(e),
                None => {
                    self.error_here(PatternErrorKind::Expected("label"));
                    break;
                }
            }
        }
        Some(if items.len() == 1 {
            items.remove(0)
        } else {
            LabelExpr::And(items)
        })
    }

    fn parse_label_unary(&mut self, colon: bool) -> Option<LabelExpr> {
        match self.kind()? {
            TokKind::Bang => {
                self.pos += 1;
                if !self.enter() {
                    return None;
                }
                let inner = self.parse_label_unary(colon);
                self.leave();
                match inner {
                    Some(e) => Some(LabelExpr::Not(Box::new(e))),
                    None => {
                        self.error_here(PatternErrorKind::Expected("label"));
                        None
                    }
                }
            }
            TokKind::Percent => {
                let t = self.peek()?;
                self.pos += 1;
                Some(LabelExpr::Wildcard(t.span))
            }
            TokKind::LParen => {
                // `(A|B)` inside a label expression.
                if !Self::is_ident(self.kind_at(1))
                    && !matches!(
                        self.kind_at(1),
                        Some(TokKind::Bang | TokKind::Percent | TokKind::LParen)
                    )
                {
                    return None;
                }
                let open = self.peek()?;
                self.pos += 1;
                if !self.enter() {
                    return None;
                }
                let inner = self.parse_label_or(colon);
                self.leave();
                if self.eat(TokKind::RParen).is_none() {
                    self.error(
                        PatternErrorKind::Expected(")"),
                        Span::new(open.span.start, self.prev_end()),
                    );
                }
                inner
            }
            TokKind::Ident { .. } if !self.at_word("where") => {
                let t = self.peek()?;
                self.pos += 1;
                Some(LabelExpr::Label(self.ident(t)))
            }
            _ => None,
        }
    }

    /// Cypher `{key: value, …}`; values are kept as raw snippets.
    fn parse_property_map(&mut self) -> Vec<PropertyPredicate> {
        let Some(open) = self.eat(TokKind::LBrace) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        loop {
            if self.eat(TokKind::RBrace).is_some() {
                break;
            }
            let Some(t) = self.peek() else {
                self.error(
                    PatternErrorKind::Expected("}"),
                    Span::new(open.span.start, self.prev_end()),
                );
                break;
            };
            if !matches!(t.kind, TokKind::Ident { .. }) {
                self.error_here(PatternErrorKind::UnexpectedToken);
                // Skip to the next comma/brace.
                while let Some(k) = self.kind() {
                    if matches!(k, TokKind::Comma | TokKind::RBrace | TokKind::RParen) {
                        break;
                    }
                    self.pos += 1;
                }
                if self.eat(TokKind::Comma).is_none() && !self.at(TokKind::RBrace) {
                    break;
                }
                continue;
            }
            self.pos += 1;
            let key = self.ident(t);
            if self.eat(TokKind::Colon).is_none() {
                self.error_here(PatternErrorKind::Expected(":"));
            }
            let value = self.capture(|p, depth| {
                depth == 0 && matches!(p.kind(), Some(TokKind::Comma | TokKind::RBrace))
            });
            out.push(PropertyPredicate { key, value });
            if self.eat(TokKind::Comma).is_none() {
                if self.eat(TokKind::RBrace).is_none() {
                    self.error(
                        PatternErrorKind::Expected("}"),
                        Span::new(open.span.start, self.prev_end()),
                    );
                }
                break;
            }
        }
        out
    }

    /// Cypher variable length inside edge brackets: `*`, `*3`, `*1..3`,
    /// `*..3`, `*2..`.
    fn parse_cypher_range(&mut self) -> Option<Quantifier> {
        let star = self.eat(TokKind::Star)?;
        let lo = self.parse_number();
        let range = self.at(TokKind::Dot) && self.kind_at(1) == Some(TokKind::Dot);
        let (min, max) = if range {
            self.pos += 2;
            let hi = self.parse_number();
            (lo.unwrap_or(1), hi)
        } else {
            match lo {
                Some(n) => (n, Some(n)),
                None => (1, None),
            }
        };
        let span = Span::new(star.span.start, self.prev_end());
        if max.is_some_and(|m| m < min) {
            self.error(PatternErrorKind::BadQuantifier, span);
        }
        Some(Quantifier { min, max, span })
    }

    /// SQL/PGQ quantifiers after an edge or group: `*`, `+`, `?`, `{n}`,
    /// `{n,}`, `{,m}`, `{n,m}`.
    fn parse_quantifier(&mut self) -> Option<Quantifier> {
        let t = self.peek()?;
        let (min, max) = match t.kind {
            TokKind::Star => {
                self.pos += 1;
                (0, None)
            }
            TokKind::Plus => {
                self.pos += 1;
                (1, None)
            }
            TokKind::Question => {
                self.pos += 1;
                (0, Some(1))
            }
            TokKind::LBrace => {
                // Only a quantifier when the brace holds numbers/commas.
                let looks = matches!(self.kind_at(1), Some(TokKind::Number | TokKind::Comma));
                if !looks {
                    return None;
                }
                self.pos += 1;
                let lo = self.parse_number();
                let (min, max) = if self.eat(TokKind::Comma).is_some() {
                    (lo.unwrap_or(0), self.parse_number())
                } else {
                    let n = lo.unwrap_or(0);
                    (n, Some(n))
                };
                if self.eat(TokKind::RBrace).is_none() {
                    self.error(
                        PatternErrorKind::Expected("}"),
                        Span::new(t.span.start, self.prev_end()),
                    );
                }
                (min, max)
            }
            _ => return None,
        };
        let span = Span::new(t.span.start, self.prev_end());
        if max.is_some_and(|m| m < min) {
            self.error(PatternErrorKind::BadQuantifier, span);
        }
        Some(Quantifier { min, max, span })
    }

    /// Full (`-[…]->`, `<-[…]-`, `-[…]-`, `<-[…]->`, `~[…]~`) and
    /// abbreviated (`->`, `<-`, `-`, `<->`, `~`, Cypher `-->`, `<--`, `--`)
    /// edges, plus a trailing quantifier.
    fn parse_edge(&mut self) -> Option<EdgePattern> {
        let start = self.here();
        let left = self.eat(TokKind::Lt).is_some();
        let tilde = if self.eat(TokKind::Minus).is_some() {
            false
        } else if self.eat(TokKind::Tilde).is_some() {
            true
        } else {
            self.error(
                PatternErrorKind::BadArrow,
                Span::new(start, self.prev_end()),
            );
            return None;
        };
        let mut cypher_quant: Option<Quantifier> = None;
        let mut filler = ElementFiller::default();
        let full = self.at(TokKind::LBracket);
        if let Some(open) = self.eat(TokKind::LBracket) {
            let quant_slot = if self.syntax == PatternSyntax::Cypher {
                Some(&mut cypher_quant)
            } else {
                None
            };
            filler = self.parse_filler(TokKind::RBracket, open.span.end, quant_slot);
            if self.eat(TokKind::RBracket).is_none() {
                self.error(
                    PatternErrorKind::UnclosedEdge,
                    Span::new(start, self.prev_end()),
                );
            }
            let closer = if tilde {
                TokKind::Tilde
            } else {
                TokKind::Minus
            };
            if self.eat(closer).is_none() {
                self.error_here(PatternErrorKind::Expected(if tilde { "~" } else { "-" }));
            }
        } else if self.syntax == PatternSyntax::Cypher && !tilde {
            // `--`, `-->`, `<--`.
            self.eat(TokKind::Minus);
        }
        let right = self.eat(TokKind::Gt).is_some();
        let direction = match (tilde, left, right) {
            (true, false, false) => EdgeDirection::Undirected,
            (true, _, _) => EdgeDirection::Any,
            (false, false, true) => EdgeDirection::Right,
            (false, true, false) => EdgeDirection::Left,
            (false, _, _) => EdgeDirection::Any,
        };
        let quantifier = match cypher_quant {
            Some(q) => Some(q),
            None => self.parse_quantifier(),
        };
        Some(EdgePattern {
            filler,
            direction,
            full,
            quantifier,
            span: Span::new(start, self.prev_end()),
        })
    }

    /// Consume tokens until `stop(self, depth)` is true at a token (or end of
    /// input), tracking bracket depth; returns the covered source text.
    fn capture(&mut self, stop: impl Fn(&Self, i32) -> bool) -> Snippet {
        let start = self.here();
        let mut depth: i32 = 0;
        while let Some(k) = self.kind() {
            if stop(self, depth) {
                break;
            }
            match k {
                TokKind::LParen | TokKind::LBracket | TokKind::LBrace => depth += 1,
                TokKind::RParen | TokKind::RBracket | TokKind::RBrace => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                _ => {}
            }
            self.pos += 1;
        }
        let end = self.prev_end().max(start);
        let span = Span::new(start, end);
        Snippet {
            text: span.slice(self.text).to_string(),
            span,
        }
    }
}
