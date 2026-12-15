//! Recovering statement parser. [`StatementParser`] is one impl split across
//! sibling modules by concern: statement dispatch and shared name/type
//! parsing live here; `ddl` covers CREATE/ALTER definitions, `query` covers
//! SELECT/WITH scanning and reference harvesting, `dml` covers
//! INSERT/UPDATE/DELETE/EXEC, and `support` holds token- and text-capture
//! helpers.

mod ddl;
mod dml;
mod query;
mod support;
#[cfg(test)]
mod tests;

use crate::sqllex::{TokenCursor, TokenKind};
use crate::sqlmodel::{Dialect, ObjectRef, Span, SqlName, TypeRef};

use crate::sqlparse::tree::{CteDef, DerivedSource, StatementNode, SymbolUse};

pub(crate) struct StatementParser<'c, 'a> {
    pub(crate) cur: &'c mut TokenCursor<'a>,
    pub(crate) dialect: Dialect,
    pub(crate) references: &'c mut Vec<SymbolUse>,
    pub(crate) ctes: &'c mut Vec<CteDef>,
    pub(crate) derived: &'c mut Vec<DerivedSource>,
    /// ClickHouse scalar CTE aliases (`WITH <expr> AS <alias>`) visible in this statement.
    pub(crate) scalar_ctes: Vec<String>,
    /// ClickHouse lambda parameters `(paren_depth, name)` active in the current expression.
    pub(crate) lambda_params: Vec<(u32, String)>,
}

impl<'c, 'a> StatementParser<'c, 'a> {
    /// Token spans are document-absolute (the splitter lexes the whole
    /// document once), so output spans are the token spans unchanged.
    pub(crate) fn span(&self, s: Span) -> Span {
        s
    }

    pub(crate) fn parse_statement(&mut self) -> Option<StatementNode> {
        let first_text = self.cur.peek()?.text;
        let mut buf = [0u8; 24];
        match support::ascii_lower_bytes(first_text, &mut buf) {
            // ALTER PROCEDURE/FUNCTION/VIEW share CREATE's structure; routing
            // them here lets the routine/view body be harvested for table
            // sources so `alias.`-dot completion works inside an altered body.
            Some(b"create" | b"alter") => self.parse_create(),
            Some(b"with") => self.parse_with(),
            Some(b"select") => Some(self.parse_select()),
            Some(b"insert") => Some(self.parse_insert()),
            Some(b"update") => Some(self.parse_update()),
            Some(b"delete") => Some(self.parse_delete()),
            // MySQL/SQLite `REPLACE INTO` has INSERT's shape.
            Some(b"replace") => Some(self.parse_insert()),
            // MERGE stays opaque as a statement, but its target and USING
            // sources are harvested tolerantly so they ground and complete.
            Some(b"merge") => {
                let start = self.cur.peek().map(|t| t.span.start).unwrap_or(0);
                let end = self.harvest_routine_body();
                Some(StatementNode::Opaque {
                    span: self.span(Span::new(start, end)),
                    head: "merge".into(),
                })
            }
            Some(b"exec" | b"execute" | b"call") => Some(self.parse_exec()),
            _ => {
                let head = first_text.to_ascii_lowercase();
                let start = self.cur.peek().map(|t| t.span.start).unwrap_or(0);
                let mut end = start;
                while let Some(t) = self.cur.advance() {
                    end = t.span.end;
                }
                Some(StatementNode::Opaque {
                    span: self.span(Span::new(start, end)),
                    head,
                })
            }
        }
    }

    // -- shared pieces ------------------------------------------------------

    /// Parse a possibly dotted object name: [a.][b.]c
    pub(crate) fn parse_object_ref(&mut self) -> Option<(ObjectRef, Span)> {
        let mut parts: Vec<(SqlName, Span)> = Vec::with_capacity(3);
        loop {
            let t = match self.cur.peek() {
                Some(t) if t.is_word() => *t,
                _ => break,
            };
            self.cur.advance();
            parts.push((
                SqlName::new(t.ident_text(), self.dialect, t.ident_quoted()),
                t.span,
            ));
            if self.cur.eat_kind(TokenKind::Dot).is_none() {
                break;
            }
        }
        if parts.is_empty() {
            return None;
        }
        let span = Span::new(parts[0].1.start, parts[parts.len() - 1].1.end);
        let mut iter = parts.into_iter();
        let p0 = iter.next().expect("non-empty").0;
        let reference = match (iter.next(), iter.next()) {
            (None, _) => ObjectRef::bare(p0),
            (Some((p1, _)), None) => ObjectRef::new(None, Some(p0), p1),
            (Some((p1, _)), Some((p2, _))) => ObjectRef::new(Some(p0), Some(p1), p2),
        };
        Some((reference, self.span(span)))
    }

    pub(crate) fn parse_type(&mut self) -> Option<TypeRef> {
        let t = self.cur.peek()?;
        if !t.is_word() {
            return None;
        }
        let mut native = t.text.to_string();
        self.cur.advance();
        // Multi-word types: double precision, character varying, timestamp
        // with time zone …
        loop {
            let next = match self.cur.peek() {
                Some(n) if n.is_word() => n.text,
                _ => break,
            };
            let continues = next.eq_ignore_ascii_case("precision")
                || next.eq_ignore_ascii_case("varying")
                || next.eq_ignore_ascii_case("time")
                || next.eq_ignore_ascii_case("zone")
                || next.eq_ignore_ascii_case("local")
                || (next.eq_ignore_ascii_case("with")
                    && self
                        .cur
                        .peek_n(1)
                        .map(|n| n.text.eq_ignore_ascii_case("time"))
                        .unwrap_or(false));
            if !continues {
                break;
            }
            native.push(' ');
            native.push_str(self.cur.advance().expect("peeked").text);
        }
        // Type parameters: (n), (p,s), (max)
        if self
            .cur
            .peek()
            .map(|t| t.kind == TokenKind::LParen)
            .unwrap_or(false)
        {
            native.push('(');
            self.cur.advance();
            let mut depth = 1;
            while let Some(t) = self.cur.advance() {
                match t.kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                native.push_str(t.text);
            }
            native.push(')');
        }
        // MySQL unsigned suffix folds into the native spelling.
        if self
            .cur
            .peek()
            .map(|t| t.keyword_eq("unsigned"))
            .unwrap_or(false)
        {
            native.push(' ');
            native.push_str(self.cur.advance().expect("peeked").text);
        }
        Some(TypeRef::parse(&native, self.dialect))
    }
}
