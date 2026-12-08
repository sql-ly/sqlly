//! Property graph DDL parsing.
//!
//! Feature 1: parse `CREATE / ALTER / DROP PROPERTY GRAPH` into a
//! [`PropertyGraph`] for highlighting, formatting, diagnostics, IntelliSense
//! on graphs the script itself defines, and the designer's round trip (8).
//! Owner: see `docs/graph/ownership.md`.
//!
//! The grammar is ISO SQL/PGQ as PostgreSQL 19, Oracle 23ai and DuckPGQ
//! write it:
//!
//! ```text
//! CREATE [OR REPLACE] [TEMP] PROPERTY GRAPH [IF NOT EXISTS] name
//!   VERTEX TABLES ( element [, …] )
//!   [ EDGE TABLES ( element [, …] ) ]
//! element := table [AS alias] [KEY (col, …)]
//!            [SOURCE [KEY (col, …) REFERENCES] vertex [(col, …)]
//!             DESTINATION [KEY (col, …) REFERENCES] vertex [(col, …)]]
//!            { DEFAULT LABEL [props] | LABEL name [props] | props }…
//! props   := PROPERTIES (expr [AS name], …) | PROPERTIES [ARE] ALL COLUMNS
//!            [EXCEPT (col, …)] | NO PROPERTIES
//! ```
//!
//! Pure and tolerant like the pattern parser: it always returns what it
//! understood plus errors, never panics, and always advances.

use serde::Serialize;
use sqlly_lang::graph::pattern::Span;
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, LabelDef, PropertyDef, PropertyGraph, TableRef,
    VertexTable, name_eq,
};
use sqlly_lang::sqlmodel::IdentifierFold;

use super::sites::{Host, ddl_sites};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DdlKind {
    Create,
    Alter,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DdlErrorKind {
    /// A specific word or token was required.
    Expected(&'static str),
    UnexpectedToken,
    MissingGraphName,
    MissingVertexTables,
    EmptyElementList,
    UnclosedParen,
    /// `PROPERTIES (a + b)` with no `AS name`.
    PropertyNeedsName,
    /// An edge's SOURCE/DESTINATION names no vertex table of the graph.
    UnknownVertexTable,
    DuplicateElementAlias,
    /// SOURCE/DESTINATION KEY column count differs from the referenced key.
    KeyArity,
    /// A vertex table with SOURCE / DESTINATION, or an edge without them.
    MisplacedEndpoint,
}

impl DdlErrorKind {
    /// Stable key for i18n lookups (`graph.grammar.ddl.<key>`).
    pub fn key(self) -> &'static str {
        match self {
            DdlErrorKind::Expected(_) => "expected",
            DdlErrorKind::UnexpectedToken => "unexpected_token",
            DdlErrorKind::MissingGraphName => "missing_graph_name",
            DdlErrorKind::MissingVertexTables => "missing_vertex_tables",
            DdlErrorKind::EmptyElementList => "empty_element_list",
            DdlErrorKind::UnclosedParen => "unclosed_paren",
            DdlErrorKind::PropertyNeedsName => "property_needs_name",
            DdlErrorKind::UnknownVertexTable => "unknown_vertex_table",
            DdlErrorKind::DuplicateElementAlias => "duplicate_element_alias",
            DdlErrorKind::KeyArity => "key_arity",
            DdlErrorKind::MisplacedEndpoint => "misplaced_endpoint",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DdlError {
    pub kind: DdlErrorKind,
    pub span: Span,
    /// The name the error is about, when there is one.
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ElementKind {
    Vertex,
    Edge,
}

/// One label clause of an element, with its span (from `LABEL`/`DEFAULT`/
/// `PROPERTIES` to the end of its properties).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DdlLabel {
    pub name: String,
    /// The label name token; `None` for a default label.
    pub name_span: Option<Span>,
    pub span: Span,
}

/// One element table as written, with the spans the formatter and the
/// diagnostics need.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DdlElement {
    pub kind: ElementKind,
    pub alias: String,
    pub span: Span,
    /// `table [AS alias] [KEY (…)]`.
    pub head: Span,
    pub source: Option<Span>,
    pub destination: Option<Span>,
    /// The vertex names after SOURCE / DESTINATION.
    pub source_vertex: Option<(String, Span)>,
    pub destination_vertex: Option<(String, Span)>,
    pub labels: Vec<DdlLabel>,
}

/// `ALTER PROPERTY GRAPH` actions SQLly understands; anything else (OWNER
/// TO, RENAME TO, SET SCHEMA, ALTER … TABLE) is accepted without detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum AlterAction {
    AddTables,
    DropVertexTables(Vec<String>),
    DropEdgeTables(Vec<String>),
    Other,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParsedGraphDdl {
    pub kind: DdlKind,
    /// CREATE: the whole graph. ALTER: the graph name plus any added
    /// tables. DROP: the (first) graph name only.
    pub graph: PropertyGraph,
    pub name_span: Option<Span>,
    /// `VERTEX TABLES ( … )` / `EDGE TABLES ( … )` list spans (inside the
    /// parens).
    pub vertex_list: Option<Span>,
    pub edge_list: Option<Span>,
    pub elements: Vec<DdlElement>,
    pub alter: Vec<AlterAction>,
    pub errors: Vec<DdlError>,
    /// True when the statement holds a comment (the formatter keeps it as
    /// written rather than risk moving it).
    pub has_comments: bool,
}

/// Resolve a table's columns, for `PROPERTIES ARE ALL COLUMNS` and the
/// default property set. Return `None` when the table is unknown.
pub type ColumnResolver<'a> = &'a dyn Fn(&TableRef) -> Option<Vec<String>>;

/// Parse one property graph DDL statement. Spans are relative to `stmt`.
pub fn parse_graph_ddl(stmt: &str) -> ParsedGraphDdl {
    parse_graph_ddl_with(stmt, &|_| None)
}

/// [`parse_graph_ddl`] with a column resolver for `ALL COLUMNS`.
pub fn parse_graph_ddl_with(stmt: &str, columns: ColumnResolver<'_>) -> ParsedGraphDdl {
    parse(stmt, columns, IdentifierFold::Exact)
}

/// [`parse_graph_ddl`] reading names the way an engine stores them:
/// unquoted names folded by `fold` (`LABEL Person` is `person` on
/// PostgreSQL, `PERSON` on Oracle), quoted ones kept as written. What
/// IntelliSense needs to know whether a name must be quoted when inserted.
pub fn parse_graph_ddl_folded(stmt: &str, fold: IdentifierFold) -> ParsedGraphDdl {
    parse(stmt, &|_| None, fold)
}

fn parse(stmt: &str, columns: ColumnResolver<'_>, fold: IdentifierFold) -> ParsedGraphDdl {
    let toks = lex(stmt);
    let has_comments = toks.iter().any(|t| t.kind == K::Comment);
    let toks: Vec<Tok> = toks.into_iter().filter(|t| t.kind != K::Comment).collect();
    let mut p = P {
        text: stmt,
        toks,
        pos: 0,
        errors: Vec::new(),
        columns,
        fold,
    };
    let mut out = p.statement();
    out.has_comments = has_comments;
    out.errors.append(&mut p.errors);
    out
}

/// Every graph the script defines with `CREATE PROPERTY GRAPH` (later
/// `ALTER … ADD` statements folded in, `DROP` removing it), for
/// IntelliSense and lint on graphs that are not on the server yet.
pub fn scripted_graphs(text: &str, host: Host) -> Vec<PropertyGraph> {
    let mut out: Vec<PropertyGraph> = Vec::new();
    // Runs per keystroke from IntelliSense: skip scripts that cannot hold
    // property graph DDL without scanning their statements.
    let b = text.as_bytes();
    if !b.windows(8).any(|w| w.eq_ignore_ascii_case(b"property")) {
        return out;
    }
    let Host::Sql(dialect) = host else {
        return out;
    };
    for site in ddl_sites(text, dialect) {
        // Names as the engine will store them, so completion quotes exactly
        // the ones that need it.
        let parsed = parse_graph_ddl_folded(site.slice(text), dialect.identifier_fold());
        let name = parsed.graph.name.clone();
        match parsed.kind {
            DdlKind::Create => {
                out.retain(|g| !name_eq(&g.name, &name));
                if !name.is_empty() {
                    out.push(parsed.graph);
                }
            }
            DdlKind::Alter => {
                if let Some(g) = out.iter_mut().find(|g| name_eq(&g.name, &name)) {
                    g.vertex_tables.extend(parsed.graph.vertex_tables);
                    g.edge_tables.extend(parsed.graph.edge_tables);
                    for a in &parsed.alter {
                        match a {
                            AlterAction::DropVertexTables(names) => g
                                .vertex_tables
                                .retain(|v| !names.iter().any(|n| name_eq(n, &v.alias))),
                            AlterAction::DropEdgeTables(names) => g
                                .edge_tables
                                .retain(|e| !names.iter().any(|n| name_eq(n, &e.alias))),
                            _ => {}
                        }
                    }
                }
            }
            DdlKind::Drop => out.retain(|g| !name_eq(&g.name, &name)),
        }
    }
    out
}

// ---- lexer --------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum K {
    Word,
    Quoted,
    Str,
    Num,
    Punct(u8),
    Comment,
    Other,
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: K,
    span: Span,
}

fn lex(text: &str) -> Vec<Tok> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let start = i;
        let kind = if c.is_ascii_whitespace() {
            i += 1;
            continue;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            K::Comment
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            K::Comment
        } else if c == b'\'' || c == b'"' || c == b'`' || c == b'[' {
            let close = if c == b'[' { b']' } else { c };
            i += 1;
            loop {
                if i >= b.len() {
                    break;
                }
                if b[i] == close {
                    if close != b']' && b.get(i + 1) == Some(&close) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            if c == b'\'' { K::Str } else { K::Quoted }
        } else if c.is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                i += 1;
            }
            K::Num
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 || c == b'#' || c == b'@' {
            while i < b.len()
                && (b[i].is_ascii_alphanumeric()
                    || b[i] == b'_'
                    || b[i] == b'$'
                    || b[i] == b'#'
                    || b[i] >= 0x80)
            {
                i += 1;
            }
            if i == start {
                i += 1;
            }
            K::Word
        } else if b"(),.;*".contains(&c) {
            i += 1;
            K::Punct(c)
        } else {
            i += 1;
            K::Other
        };
        out.push(Tok {
            kind,
            span: Span::new(start, i),
        });
    }
    out
}

fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    if b.len() >= 2 {
        let (f, l) = (b[0], b[b.len() - 1]);
        if (f == b'"' && l == b'"') || (f == b'`' && l == b'`') || (f == b'[' && l == b']') {
            let inner = &s[1..s.len() - 1];
            return match f {
                b'"' => inner.replace("\"\"", "\""),
                b'`' => inner.replace("``", "`"),
                _ => inner.to_string(),
            };
        }
    }
    s.to_string()
}

// ---- parser -------------------------------------------------------------

struct P<'t, 'c> {
    text: &'t str,
    toks: Vec<Tok>,
    pos: usize,
    errors: Vec<DdlError>,
    columns: ColumnResolver<'c>,
    /// How unquoted names are folded ([`IdentifierFold::Exact`]: as written).
    fold: IdentifierFold,
}

const ELEMENT_KEYWORDS: &[&str] = &[
    "as",
    "key",
    "source",
    "destination",
    "label",
    "default",
    "properties",
    "no",
];

impl P<'_, '_> {
    fn peek(&self) -> Option<Tok> {
        self.toks.get(self.pos).copied()
    }

    fn peek_at(&self, k: usize) -> Option<Tok> {
        self.toks.get(self.pos + k).copied()
    }

    fn text_of(&self, t: Tok) -> &str {
        t.span.slice(self.text)
    }

    /// The name a word or quoted token spells: quotes removed, unquoted
    /// words folded like the engine folds them.
    fn ident(&self, t: Tok) -> String {
        let text = self.text_of(t);
        if t.kind == K::Quoted {
            return unquote(text);
        }
        match self.fold {
            IdentifierFold::Lower => text.to_ascii_lowercase(),
            IdentifierFold::Upper => text.to_ascii_uppercase(),
            IdentifierFold::CaseInsensitive | IdentifierFold::Exact => text.to_string(),
        }
    }

    fn here(&self) -> Span {
        match self.peek() {
            Some(t) => t.span,
            None => Span::new(self.text.len(), self.text.len()),
        }
    }

    fn prev_end(&self) -> usize {
        self.pos
            .checked_sub(1)
            .and_then(|i| self.toks.get(i))
            .map_or(0, |t| t.span.end)
    }

    fn word_at(&self, k: usize, w: &str) -> bool {
        self.peek_at(k)
            .is_some_and(|t| t.kind == K::Word && self.text_of(t).eq_ignore_ascii_case(w))
    }

    fn at_word(&self, w: &str) -> bool {
        self.word_at(0, w)
    }

    fn eat_word(&mut self, w: &str) -> bool {
        if self.at_word(w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn at_punct(&self, c: u8) -> bool {
        self.peek().is_some_and(|t| t.kind == K::Punct(c))
    }

    fn eat_punct(&mut self, c: u8) -> bool {
        if self.at_punct(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn error(&mut self, kind: DdlErrorKind, span: Span) {
        // One error per position keeps a broken tail from cascading.
        if self.errors.iter().any(|e| e.span.start == span.start) {
            return;
        }
        self.errors.push(DdlError {
            kind,
            span,
            name: None,
        });
    }

    fn expect_word(&mut self, w: &'static str) -> bool {
        if self.eat_word(w) {
            return true;
        }
        let span = self.here();
        self.error(DdlErrorKind::Expected(w), span);
        false
    }

    /// A possibly dotted, possibly quoted name: returns (parts, span).
    fn name(&mut self) -> Option<(Vec<String>, Span)> {
        let t = self.peek()?;
        if !matches!(t.kind, K::Word | K::Quoted) {
            return None;
        }
        let mut parts = vec![self.ident(t)];
        let start = t.span.start;
        self.pos += 1;
        while self.at_punct(b'.')
            && self
                .peek_at(1)
                .is_some_and(|t| matches!(t.kind, K::Word | K::Quoted))
        {
            let t = self.toks[self.pos + 1];
            parts.push(self.ident(t));
            self.pos += 2;
        }
        Some((parts, Span::new(start, self.prev_end())))
    }

    /// `( name, name … )` → names; reports an unclosed paren.
    fn name_list(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        let open = self.here();
        if !self.eat_punct(b'(') {
            self.error(DdlErrorKind::Expected("("), open);
            return out;
        }
        loop {
            if self.eat_punct(b')') {
                break;
            }
            match self.name() {
                Some((parts, _)) => out.push(parts.last().cloned().unwrap_or_default()),
                None => {
                    if self.peek().is_none() {
                        self.error(DdlErrorKind::UnclosedParen, open);
                        break;
                    }
                    let span = self.here();
                    self.error(DdlErrorKind::UnexpectedToken, span);
                    self.pos += 1;
                    continue;
                }
            }
            if self.eat_punct(b',') {
                continue;
            }
            if self.eat_punct(b')') {
                break;
            }
            if self.peek().is_none() {
                self.error(DdlErrorKind::UnclosedParen, open);
                break;
            }
            let span = self.here();
            self.error(DdlErrorKind::Expected(")"), span);
            self.skip_to_close();
            break;
        }
        out
    }

    /// Skip to just past the `)` closing the current paren level.
    fn skip_to_close(&mut self) {
        let mut depth = 0i32;
        while let Some(t) = self.peek() {
            self.pos += 1;
            match t.kind {
                K::Punct(b'(') => depth += 1,
                K::Punct(b')') => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
    }

    fn statement(&mut self) -> ParsedGraphDdl {
        let mut out = ParsedGraphDdl {
            kind: DdlKind::Create,
            graph: PropertyGraph::default(),
            name_span: None,
            vertex_list: None,
            edge_list: None,
            elements: Vec::new(),
            alter: Vec::new(),
            errors: Vec::new(),
            has_comments: false,
        };
        if self.eat_word("create") {
            if self.eat_word("or") {
                self.expect_word("replace");
            }
            let _ = self.eat_word("temp") || self.eat_word("temporary");
        } else if self.eat_word("alter") {
            out.kind = DdlKind::Alter;
        } else if self.eat_word("drop") {
            out.kind = DdlKind::Drop;
        } else {
            let span = self.here();
            self.error(DdlErrorKind::Expected("CREATE"), span);
            return out;
        }
        self.expect_word("property");
        self.expect_word("graph");
        if self.at_word("if") {
            self.pos += 1;
            if out.kind == DdlKind::Create {
                self.expect_word("not");
            }
            self.expect_word("exists");
        }
        match self.name() {
            Some((parts, span)) => {
                out.graph.name = parts.last().cloned().unwrap_or_default();
                if parts.len() > 1 {
                    out.graph.schema = Some(parts[parts.len() - 2].clone());
                }
                out.name_span = Some(span);
            }
            None => {
                let span = self.here();
                self.error(DdlErrorKind::MissingGraphName, span);
                return out;
            }
        }
        match out.kind {
            DdlKind::Create => self.create_body(&mut out),
            DdlKind::Alter => self.alter_body(&mut out),
            DdlKind::Drop => {
                // Further names and CASCADE / RESTRICT.
                while self.eat_punct(b',') {
                    let _ = self.name();
                }
                let _ = self.eat_word("cascade") || self.eat_word("restrict");
            }
        }
        self.eat_punct(b';');
        if let Some(t) = self.peek() {
            self.error(DdlErrorKind::UnexpectedToken, t.span);
        }
        self.check_semantics(&mut out);
        out
    }

    fn create_body(&mut self, out: &mut ParsedGraphDdl) {
        // Oracle allows OPTIONS (…) at the end; tolerate it.
        if self.eat_word("node") || self.eat_word("vertex") {
            self.expect_word("tables");
            out.vertex_list = Some(self.element_list(ElementKind::Vertex, out));
        } else {
            let span = self.here();
            self.error(DdlErrorKind::MissingVertexTables, span);
            return;
        }
        if self.eat_word("relationship") || self.eat_word("edge") {
            self.expect_word("tables");
            out.edge_list = Some(self.element_list(ElementKind::Edge, out));
        }
        if self.eat_word("options") && self.at_punct(b'(') {
            self.pos += 1;
            self.skip_to_close();
        }
    }

    fn alter_body(&mut self, out: &mut ParsedGraphDdl) {
        while let Some(t) = self.peek() {
            if t.kind == K::Punct(b';') {
                break;
            }
            if self.eat_word("add") {
                if self.eat_word("vertex") || self.eat_word("node") {
                    self.expect_word("tables");
                    let span = self.element_list(ElementKind::Vertex, out);
                    out.vertex_list.get_or_insert(span);
                } else if self.eat_word("edge") || self.eat_word("relationship") {
                    self.expect_word("tables");
                    let span = self.element_list(ElementKind::Edge, out);
                    out.edge_list.get_or_insert(span);
                } else {
                    let span = self.here();
                    self.error(DdlErrorKind::Expected("VERTEX TABLES"), span);
                    return;
                }
                out.alter.push(AlterAction::AddTables);
            } else if self.at_word("drop")
                && (self.word_at(1, "vertex")
                    || self.word_at(1, "edge")
                    || self.word_at(1, "node")
                    || self.word_at(1, "relationship"))
            {
                self.pos += 1;
                let vertex = self.eat_word("vertex") || self.eat_word("node");
                if !vertex {
                    let _ = self.eat_word("edge") || self.eat_word("relationship");
                }
                self.expect_word("tables");
                let names = self.name_list();
                let _ = self.eat_word("cascade") || self.eat_word("restrict");
                out.alter.push(if vertex {
                    AlterAction::DropVertexTables(names)
                } else {
                    AlterAction::DropEdgeTables(names)
                });
            } else {
                // ALTER … TABLE …, OWNER TO, RENAME TO, SET SCHEMA: accept
                // the rest of the statement as written.
                out.alter.push(AlterAction::Other);
                while let Some(t) = self.peek() {
                    if t.kind == K::Punct(b';') {
                        break;
                    }
                    self.pos += 1;
                }
            }
        }
        if out.alter.is_empty() {
            let span = self.here();
            self.error(DdlErrorKind::Expected("ADD"), span);
        }
    }

    /// `( element, … )`; returns the span inside the parens.
    fn element_list(&mut self, kind: ElementKind, out: &mut ParsedGraphDdl) -> Span {
        let open = self.here();
        if !self.eat_punct(b'(') {
            self.error(DdlErrorKind::Expected("("), open);
            return Span::new(open.start, open.start);
        }
        let inner_start = open.end;
        let mut count = 0;
        loop {
            if self.at_punct(b')') {
                if count == 0 {
                    self.error(DdlErrorKind::EmptyElementList, open);
                }
                let end = self.here().start;
                self.pos += 1;
                return Span::new(inner_start, end);
            }
            if self.peek().is_none() {
                self.error(DdlErrorKind::UnclosedParen, open);
                return Span::new(inner_start, self.text.len());
            }
            let before = self.pos;
            if let Some(el) = self.element(kind, out) {
                out.elements.push(el);
                count += 1;
            }
            if self.eat_punct(b',') {
                continue;
            }
            if self.at_punct(b')') || self.peek().is_none() {
                continue;
            }
            // Junk inside an element: report once and resync at `,` / `)`.
            let span = self.here();
            self.error(DdlErrorKind::UnexpectedToken, span);
            self.resync();
            if self.pos == before {
                self.pos += 1;
            }
        }
    }

    /// Skip to the next `,` or `)` at this level (not consuming it).
    fn resync(&mut self) {
        let mut depth = 0i32;
        while let Some(t) = self.peek() {
            match t.kind {
                K::Punct(b'(') => depth += 1,
                K::Punct(b')') => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                }
                K::Punct(b',') if depth == 0 => {
                    if self
                        .peek_at(1)
                        .is_some_and(|t| t.kind == K::Punct(b',') || t.kind == K::Punct(b')'))
                    {
                        self.pos += 1;
                        continue;
                    }
                    return;
                }
                _ => {}
            }
            self.pos += 1;
        }
    }

    fn element(&mut self, kind: ElementKind, out: &mut ParsedGraphDdl) -> Option<DdlElement> {
        let start = self.here().start;
        let Some((parts, _)) = self.name() else {
            let span = self.here();
            self.error(DdlErrorKind::Expected("table name"), span);
            return None;
        };
        let table = if parts.len() > 1 {
            TableRef::new(Some(&parts[parts.len() - 2]), &parts[parts.len() - 1])
        } else {
            TableRef::new(None, &parts[0])
        };
        let mut alias = table.name.clone();
        if self.eat_word("as") {
            match self.name() {
                Some((p, _)) => alias = p.last().cloned().unwrap_or_default(),
                None => {
                    let span = self.here();
                    self.error(DdlErrorKind::Expected("alias"), span);
                }
            }
        }
        let mut key = Vec::new();
        if self.eat_word("key") {
            key = self.name_list();
        }
        let head = Span::new(start, self.prev_end());
        let mut el = DdlElement {
            kind,
            alias: alias.clone(),
            span: head,
            head,
            source: None,
            destination: None,
            source_vertex: None,
            destination_vertex: None,
            labels: Vec::new(),
        };
        let mut src: Option<EdgeEndpoint> = None;
        let mut dst: Option<EdgeEndpoint> = None;
        if self.at_word("source") {
            let s = self.here().start;
            self.pos += 1;
            let (ep, v) = self.endpoint();
            el.source = Some(Span::new(s, self.prev_end()));
            el.source_vertex = v;
            src = Some(ep);
            if self.at_word("destination") {
                let s = self.here().start;
                self.pos += 1;
                let (ep, v) = self.endpoint();
                el.destination = Some(Span::new(s, self.prev_end()));
                el.destination_vertex = v;
                dst = Some(ep);
            } else {
                let span = self.here();
                self.error(DdlErrorKind::Expected("DESTINATION"), span);
            }
        }
        let mut labels: Vec<LabelDef> = Vec::new();
        loop {
            let s = self.here().start;
            if self.at_word("default") && self.word_at(1, "label") {
                self.pos += 2;
                let props = self.properties(&table);
                labels.push(LabelDef {
                    name: alias.clone(),
                    properties: props.unwrap_or_else(|| self.all_columns(&table)),
                });
                el.labels.push(DdlLabel {
                    name: alias.clone(),
                    name_span: None,
                    span: Span::new(s, self.prev_end()),
                });
            } else if self.eat_word("label") {
                let (name, name_span) = match self.name() {
                    Some((p, sp)) => (p.last().cloned().unwrap_or_default(), Some(sp)),
                    None => {
                        let span = self.here();
                        self.error(DdlErrorKind::Expected("label name"), span);
                        (String::new(), None)
                    }
                };
                // DuckPGQ discriminated labels: `LABEL x IN col (a, b)`.
                if self.eat_word("in") {
                    let _ = self.name();
                    if self.at_punct(b'(') {
                        let _ = self.name_list();
                    }
                }
                let props = self.properties(&table);
                labels.push(LabelDef {
                    name: name.clone(),
                    properties: props.unwrap_or_else(|| self.all_columns(&table)),
                });
                el.labels.push(DdlLabel {
                    name,
                    name_span,
                    span: Span::new(s, self.prev_end()),
                });
            } else if self.at_word("properties")
                || (self.at_word("no") && self.word_at(1, "properties"))
            {
                let props = self.properties(&table).unwrap_or_default();
                labels.push(LabelDef {
                    name: alias.clone(),
                    properties: props,
                });
                el.labels.push(DdlLabel {
                    name: alias.clone(),
                    name_span: None,
                    span: Span::new(s, self.prev_end()),
                });
            } else {
                break;
            }
        }
        if labels.is_empty() {
            labels.push(LabelDef {
                name: alias.clone(),
                properties: self.all_columns(&table),
            });
        }
        el.span = Span::new(start, self.prev_end());
        match kind {
            ElementKind::Vertex => {
                if let Some(s) = el.source {
                    self.error(DdlErrorKind::MisplacedEndpoint, s);
                }
                out.graph.vertex_tables.push(VertexTable {
                    alias,
                    table,
                    key,
                    labels,
                });
            }
            ElementKind::Edge => {
                let connections = match (src, dst) {
                    (Some(source), Some(destination)) => vec![EdgeConnection {
                        source,
                        destination,
                    }],
                    _ => {
                        if out.kind == DdlKind::Create || out.kind == DdlKind::Alter {
                            self.error(DdlErrorKind::MisplacedEndpoint, el.head);
                        }
                        Vec::new()
                    }
                };
                out.graph.edge_tables.push(EdgeTable {
                    alias,
                    table,
                    key,
                    connections,
                    labels,
                });
            }
        }
        Some(el)
    }

    /// After SOURCE / DESTINATION: `[KEY (cols) REFERENCES] vertex [(cols)]`.
    fn endpoint(&mut self) -> (EdgeEndpoint, Option<(String, Span)>) {
        let mut ep = EdgeEndpoint::default();
        if self.eat_word("key") {
            ep.edge_columns = self.name_list();
            self.expect_word("references");
        }
        let vertex = match self.name() {
            Some((p, span)) => {
                let n = p.last().cloned().unwrap_or_default();
                ep.vertex = n.clone();
                Some((n, span))
            }
            None => {
                let span = self.here();
                self.error(DdlErrorKind::Expected("vertex table"), span);
                None
            }
        };
        if self.at_punct(b'(') {
            ep.vertex_columns = self.name_list();
        }
        (ep, vertex)
    }

    fn all_columns(&self, table: &TableRef) -> Vec<PropertyDef> {
        (self.columns)(table)
            .unwrap_or_default()
            .iter()
            .map(|c| PropertyDef::column(c))
            .collect()
    }

    /// A properties clause, if one is here. `None` means "not written"
    /// (the default: all columns); `Some(vec![])` means `NO PROPERTIES`.
    fn properties(&mut self, table: &TableRef) -> Option<Vec<PropertyDef>> {
        if self.at_word("no") && self.word_at(1, "properties") {
            self.pos += 2;
            return Some(Vec::new());
        }
        if !self.eat_word("properties") {
            return None;
        }
        let _ = self.eat_word("are");
        if self.eat_word("all") {
            self.expect_word("columns");
            let mut cols = self.all_columns(table);
            if self.eat_word("except") {
                let except = self.name_list();
                cols.retain(|c| !except.iter().any(|e| name_eq(e, &c.name)));
            }
            return Some(cols);
        }
        let open = self.here();
        if !self.eat_punct(b'(') {
            self.error(DdlErrorKind::Expected("("), open);
            return Some(Vec::new());
        }
        let mut out = Vec::new();
        loop {
            if self.eat_punct(b')') {
                break;
            }
            if self.peek().is_none() {
                self.error(DdlErrorKind::UnclosedParen, open);
                break;
            }
            // Capture an expression up to `,` / `)` at depth 0.
            let s = self.pos;
            let mut depth = 0i32;
            while let Some(t) = self.peek() {
                match t.kind {
                    K::Punct(b'(') => depth += 1,
                    K::Punct(b')') if depth == 0 => break,
                    K::Punct(b')') => depth -= 1,
                    K::Punct(b',') if depth == 0 => break,
                    _ => {}
                }
                self.pos += 1;
            }
            let toks = &self.toks[s..self.pos];
            if !toks.is_empty() {
                let n = toks.len();
                let as_alias = n >= 3
                    && toks[n - 2].kind == K::Word
                    && self.text_of(toks[n - 2]).eq_ignore_ascii_case("as")
                    && matches!(toks[n - 1].kind, K::Word | K::Quoted);
                let span = Span::new(toks[0].span.start, toks[n - 1].span.end);
                let simple = toks
                    .iter()
                    .all(|t| matches!(t.kind, K::Word | K::Quoted | K::Punct(b'.')));
                if as_alias {
                    let expr = Span::new(toks[0].span.start, toks[n - 3].span.end);
                    let name = self.ident(toks[n - 1]);
                    let expr_text = expr.slice(self.text).trim().to_string();
                    out.push(PropertyDef {
                        expression: (!name_eq(&expr_text, &name)).then_some(expr_text),
                        name,
                        data_type: None,
                    });
                } else if simple {
                    let last = toks
                        .iter()
                        .rev()
                        .find(|t| matches!(t.kind, K::Word | K::Quoted))
                        .map(|t| self.ident(*t))
                        .unwrap_or_default();
                    out.push(PropertyDef::column(&last));
                } else {
                    self.error(DdlErrorKind::PropertyNeedsName, span);
                }
            }
            if self.eat_punct(b',') {
                continue;
            }
        }
        Some(out)
    }

    /// Model-level checks for CREATE: unknown endpoint vertices, duplicate
    /// aliases, key arity, each pinned to the element that has the problem.
    fn check_semantics(&mut self, out: &mut ParsedGraphDdl) {
        if out.kind != DdlKind::Create {
            return;
        }
        let g = &out.graph;
        let mut seen: Vec<&str> = Vec::new();
        for el in &out.elements {
            if seen.iter().any(|s| name_eq(s, &el.alias)) {
                out.errors.push(DdlError {
                    kind: DdlErrorKind::DuplicateElementAlias,
                    span: el.head,
                    name: Some(el.alias.clone()),
                });
            } else {
                seen.push(&el.alias);
            }
            if el.kind != ElementKind::Edge {
                continue;
            }
            let Some(edge) = g.edge(&el.alias) else {
                continue;
            };
            for (which, vertex) in [
                (
                    &el.source_vertex,
                    edge.connections.first().map(|c| &c.source),
                ),
                (
                    &el.destination_vertex,
                    edge.connections.first().map(|c| &c.destination),
                ),
            ] {
                let (Some((name, span)), Some(ep)) = (which, vertex) else {
                    continue;
                };
                match g.vertex(name) {
                    None => out.errors.push(DdlError {
                        kind: DdlErrorKind::UnknownVertexTable,
                        span: *span,
                        name: Some(name.clone()),
                    }),
                    Some(v) => {
                        let target = if ep.vertex_columns.is_empty() {
                            v.key.len()
                        } else {
                            ep.vertex_columns.len()
                        };
                        if !ep.edge_columns.is_empty()
                            && target > 0
                            && ep.edge_columns.len() != target
                        {
                            out.errors.push(DdlError {
                                kind: DdlErrorKind::KeyArity,
                                span: *span,
                                name: Some(name.clone()),
                            });
                        }
                    }
                }
            }
        }
    }
}

/// Words that start a clause inside an element (used by the highlighter to
/// colour DDL keywords and by IntelliSense to offer the next clause).
pub fn element_keywords() -> &'static [&'static str] {
    ELEMENT_KEYWORDS
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOCIAL: &str = "CREATE PROPERTY GRAPH social
  VERTEX TABLES (
    person KEY (id) LABEL Person PROPERTIES (id, name, age),
    company KEY (id) LABEL Company PROPERTIES (id, name)
  )
  EDGE TABLES (
    knows KEY (id)
      SOURCE KEY (person_id) REFERENCES person (id)
      DESTINATION KEY (other_person_id) REFERENCES person (id)
      LABEL Knows PROPERTIES (since),
    works_at
      SOURCE KEY (person_id) REFERENCES person (id)
      DESTINATION KEY (company_id) REFERENCES company (id)
      LABEL WorksAt PROPERTIES (role, salary * 12 AS yearly)
  );";

    #[test]
    fn parses_create_into_model() {
        let p = parse_graph_ddl(SOCIAL);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.kind, DdlKind::Create);
        let g = &p.graph;
        assert_eq!(g.name, "social");
        assert_eq!(g.vertex_labels(), vec!["Person", "Company"]);
        assert_eq!(g.edge_labels(), vec!["Knows", "WorksAt"]);
        assert_eq!(
            g.edge_labels_between(Some("Person"), Some("Company")),
            vec!["WorksAt"]
        );
        let props: Vec<_> = g
            .properties_of_label("WorksAt")
            .iter()
            .map(|p| (p.name.clone(), p.expression.clone()))
            .collect();
        assert_eq!(
            props,
            vec![
                ("role".into(), None),
                ("yearly".into(), Some("salary * 12".into()))
            ]
        );
        assert!(g.validate().is_empty(), "{:?}", g.validate());
        assert_eq!(p.elements.len(), 4);
        let knows = &p.elements[2];
        assert_eq!(
            knows.source.unwrap().slice(SOCIAL),
            "SOURCE KEY (person_id) REFERENCES person (id)"
        );
        assert_eq!(knows.labels[0].name_span.unwrap().slice(SOCIAL), "Knows");
    }

    #[test]
    fn default_labels_and_all_columns() {
        let cols = |t: &TableRef| match t.name.as_str() {
            "person" => Some(vec![
                "id".to_string(),
                "name".to_string(),
                "secret".to_string(),
            ]),
            _ => None,
        };
        let p = parse_graph_ddl_with(
            "create property graph g vertex tables (person, public.person as p2 properties are all columns except (secret) default label)",
            &cols,
        );
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let g = &p.graph;
        assert_eq!(g.vertex_labels(), vec!["person", "p2"]);
        let p1: Vec<_> = g.vertex_tables[0].labels[0]
            .properties
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(p1, vec!["id", "name", "secret"]);
        let p2: Vec<_> = g.vertex_tables[1].labels[0]
            .properties
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(p2, vec!["id", "name"]);
        assert_eq!(g.vertex_tables[1].table.schema.as_deref(), Some("public"));
    }

    #[test]
    fn oracle_and_duckpgq_spellings() {
        let oracle = "CREATE PROPERTY GRAPH bank_graph
  VERTEX TABLES (bank_accounts KEY (id) LABEL account PROPERTIES (id, name))
  EDGE TABLES (bank_transfers KEY (txn_id)
    SOURCE KEY (src_acct_id) REFERENCES bank_accounts (id)
    DESTINATION KEY (dst_acct_id) REFERENCES bank_accounts (id)
    LABEL transfer PROPERTIES ARE ALL COLUMNS)";
        let p = parse_graph_ddl(oracle);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let duck = "CREATE PROPERTY GRAPH snb VERTEX TABLES (Person, Organisation LABEL Organisation IN typemask(company, university)) EDGE TABLES (Person_knows_person SOURCE KEY (Person1Id) REFERENCES Person (id) DESTINATION KEY (Person2Id) REFERENCES Person (id) LABEL Knows)";
        let p = parse_graph_ddl(duck);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.graph.edge_labels(), vec!["Knows"]);
        // PostgreSQL's short endpoint form (foreign key inferred).
        let short =
            "CREATE PROPERTY GRAPH g VERTEX TABLES (a, b) EDGE TABLES (ab SOURCE a DESTINATION b)";
        let p = parse_graph_ddl(short);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            p.graph.edge_labels_between(Some("a"), Some("b")),
            vec!["ab"]
        );
    }

    #[test]
    fn alter_and_drop() {
        let p = parse_graph_ddl(
            "ALTER PROPERTY GRAPH social ADD VERTEX TABLES (tag KEY (id) LABEL Tag)",
        );
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.kind, DdlKind::Alter);
        assert_eq!(p.graph.vertex_labels(), vec!["Tag"]);
        let p =
            parse_graph_ddl("alter property graph social drop edge tables (knows, likes) cascade");
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            p.alter,
            vec![AlterAction::DropEdgeTables(vec![
                "knows".into(),
                "likes".into()
            ])]
        );
        let p = parse_graph_ddl("ALTER PROPERTY GRAPH social OWNER TO bob");
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let p = parse_graph_ddl("DROP PROPERTY GRAPH IF EXISTS app.social CASCADE;");
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.graph.name, "social");
        assert_eq!(p.graph.schema.as_deref(), Some("app"));
    }

    #[test]
    fn reports_structural_errors_with_spans() {
        let sql = "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id), person) EDGE TABLES (k SOURCE KEY (a, b) REFERENCES person (id) DESTINATION ghost LABEL K PROPERTIES (x + 1))";
        let p = parse_graph_ddl(sql);
        let kinds: Vec<_> = p.errors.iter().map(|e| e.kind).collect();
        assert!(
            kinds.contains(&DdlErrorKind::DuplicateElementAlias),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&DdlErrorKind::UnknownVertexTable),
            "{kinds:?}"
        );
        assert!(kinds.contains(&DdlErrorKind::KeyArity), "{kinds:?}");
        assert!(
            kinds.contains(&DdlErrorKind::PropertyNeedsName),
            "{kinds:?}"
        );
        let ghost = p
            .errors
            .iter()
            .find(|e| e.kind == DdlErrorKind::UnknownVertexTable)
            .unwrap();
        assert_eq!(ghost.span.slice(sql), "ghost");
        let p = parse_graph_ddl("CREATE PROPERTY GRAPH g VERTEX TABLES (a, b");
        assert!(
            p.errors
                .iter()
                .any(|e| e.kind == DdlErrorKind::UnclosedParen)
        );
        let p = parse_graph_ddl("CREATE PROPERTY GRAPH");
        assert!(
            p.errors
                .iter()
                .any(|e| e.kind == DdlErrorKind::MissingGraphName)
        );
        let p = parse_graph_ddl("CREATE PROPERTY GRAPH g EDGE TABLES (x)");
        assert!(
            p.errors
                .iter()
                .any(|e| e.kind == DdlErrorKind::MissingVertexTables)
        );
        let p =
            parse_graph_ddl("CREATE PROPERTY GRAPH g VERTEX TABLES (a) EDGE TABLES (e LABEL E)");
        assert!(
            p.errors
                .iter()
                .any(|e| e.kind == DdlErrorKind::MisplacedEndpoint)
        );
    }

    #[test]
    fn scripted_graphs_follow_the_script() {
        let script = format!(
            "{SOCIAL}\nALTER PROPERTY GRAPH social ADD VERTEX TABLES (tag LABEL Tag);\nCREATE PROPERTY GRAPH other VERTEX TABLES (x);\nDROP PROPERTY GRAPH other;"
        );
        let graphs = scripted_graphs(&script, Host::Sql(sqlly_lang::sqlmodel::Dialect::Postgres));
        assert_eq!(graphs.len(), 1);
        // Names as PostgreSQL stores them: the unquoted `LABEL Person` is
        // `person` there, so completion inserts it bare.
        assert_eq!(graphs[0].vertex_labels(), vec!["person", "company", "tag"]);
    }

    #[test]
    fn scripted_graphs_fold_unquoted_names_like_the_engine() {
        let script = "CREATE PROPERTY GRAPH G VERTEX TABLES (Person KEY (id) LABEL \"Person\" PROPERTIES (Id, \"FullName\"), company LABEL Company)";
        let pg = scripted_graphs(script, Host::Sql(sqlly_lang::sqlmodel::Dialect::Postgres));
        assert_eq!(pg[0].name, "g");
        assert_eq!(pg[0].vertex_labels(), vec!["Person", "company"]);
        let props: Vec<_> = pg[0]
            .properties_of_label("Person")
            .iter()
            .map(|p| p.name.clone())
            .collect();
        assert_eq!(props, vec!["id", "FullName"]);
        let ora = scripted_graphs(script, Host::Sql(sqlly_lang::sqlmodel::Dialect::Oracle));
        assert_eq!(ora[0].vertex_labels(), vec!["Person", "COMPANY"]);
        let mssql = scripted_graphs(script, Host::Sql(sqlly_lang::sqlmodel::Dialect::SqlServer));
        assert_eq!(mssql[0].vertex_labels(), vec!["Person", "Company"]);
        // The plain parser (designer, formatter) keeps names as written.
        assert_eq!(
            parse_graph_ddl(script).graph.vertex_labels(),
            vec!["Person", "Company"]
        );
    }

    #[test]
    fn every_prefix_parses_without_panicking() {
        for end in 0..=SOCIAL.len() {
            if SOCIAL.is_char_boundary(end) {
                let _ = parse_graph_ddl(&SOCIAL[..end]);
            }
        }
        for s in [
            "",
            "(",
            ")",
            "create",
            "create property graph g vertex tables ((((",
            "drop property graph ,,,",
        ] {
            let _ = parse_graph_ddl(s);
        }
    }
}
