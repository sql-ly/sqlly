//! Query-body scanning: SELECT statements, WITH/CTE harvesting, table
//! sources with aliases, qualified and bare predicate columns, and the
//! tolerant routine-body harvest. Iterative throughout — hostile input can
//! never grow the stack.

use crate::sqllex::{NumberShape, TokenKind};
use crate::sqlmodel::{Dialect, ObjectRef, Span, SqlName};

use super::StatementParser;
use super::support::{
    ascii_lower_bytes, is_clause_keyword, is_keyword_arg_function, is_tsql_table_hint,
};
use crate::sqlparse::tree::{
    CteDef, DerivedSource, QueryNode, StatementNode, SymbolUse, TableSource, UseKind,
};

/// What a parsed source name stands for (see `Parser::source_ref_kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceKind {
    /// A catalog table (or view): grounded and resolved.
    Table,
    /// A table-valued function call: columns the catalog never saw, so an
    /// opaque source.
    Function,
    /// MySQL's `DUAL`: contributes no columns, neither grounded nor opaque.
    Nothing,
}

impl<'c, 'a> StatementParser<'c, 'a> {
    pub(crate) fn parse_select(&mut self) -> StatementNode {
        let start = self.cur.peek().map(|t| t.span.start).unwrap_or(0);
        let mut node = QueryNode::default();
        let end = self.scan_query_body(&mut node);
        node.span = self.span(Span::new(start, end));
        StatementNode::Select(node)
    }

    /// Walk a query's token stream to its end, harvesting FROM/JOIN table
    /// sources, `alias.column` qualifiers, and — inside WHERE / JOIN ON
    /// predicates only — bare column candidates. Tracks the current clause so
    /// predicate uses carry `in_predicate` and bare candidates are never
    /// recorded where select-list aliases could legally appear (ORDER BY,
    /// GROUP BY, HAVING, the select list itself). Iterative throughout;
    /// subqueries in predicates are skipped wholesale so their inner columns
    /// never leak into the outer scope's candidates. Returns the end offset.
    pub(crate) fn scan_query_body(&mut self, node: &mut QueryNode) -> usize {
        let mut end = self.cur.peek().map(|t| t.span.start).unwrap_or(0);
        // in_predicate: WHERE / ON / HAVING (tenant checks care about all
        // three). bare_ok: WHERE / ON only (HAVING can reference select
        // aliases on MySQL).
        let mut in_predicate = false;
        let mut bare_ok = false;
        let mut paren_depth: u32 = 0;
        // The previous meaningful token's text, for the `::` cast
        // and COLLATE exclusions.
        let mut prev_text: Option<&'a str> = None;
        while let Some(t) = self.cur.peek().copied() {
            if paren_depth == 0
                && t.keyword_eq("join")
                && prev_text.is_some_and(|p| p.eq_ignore_ascii_case("array"))
            {
                // ClickHouse `[LEFT] ARRAY JOIN expr [AS alias], …`: targets
                // are array expressions/columns, not catalog tables.
                in_predicate = false;
                bare_ok = false;
                prev_text = Some(t.text);
                self.cur.advance();
                self.parse_array_join_targets(node);
                end = self.cur.peek().map(|t| t.span.start).unwrap_or(end);
                continue;
            }
            if paren_depth == 0 && (t.keyword_eq("from") || t.keyword_eq("join")) {
                in_predicate = false;
                bare_ok = false;
                prev_text = Some(t.text);
                self.cur.advance();
                self.parse_source_with_operators(node);
                // SQL-92 comma joins: `FROM a, b, (SELECT …) d` lists more
                // sources behind commas.
                while self
                    .cur
                    .peek()
                    .map(|n| n.kind == TokenKind::Comma)
                    .unwrap_or(false)
                {
                    self.cur.advance();
                    self.parse_source_with_operators(node);
                }
                end = self.cur.peek().map(|t| t.span.start).unwrap_or(end);
                continue;
            }
            if paren_depth == 0
                && t.is_word()
                && !t.ident_quoted()
                && t.text.eq_ignore_ascii_case("apply")
                && prev_text.is_some_and(|p| {
                    p.eq_ignore_ascii_case("cross") || p.eq_ignore_ascii_case("outer")
                })
            {
                // T-SQL / Oracle `CROSS APPLY` / `OUTER APPLY`: a source in
                // join position, usually a table-valued function or a
                // correlated subquery whose columns the catalog never saw.
                in_predicate = false;
                bare_ok = false;
                prev_text = Some("apply");
                self.cur.advance();
                self.parse_source_with_operators(node);
                end = self.cur.peek().map(|t| t.span.start).unwrap_or(end);
                continue;
            }
            if paren_depth == 0
                && t.keyword_eq("on")
                && self
                    .cur
                    .peek_n(1)
                    .map(|n| {
                        n.text.eq_ignore_ascii_case("conflict")
                            || n.text.eq_ignore_ascii_case("duplicate")
                    })
                    .unwrap_or(false)
            {
                // INSERT upsert tail (`ON CONFLICT …` / `ON DUPLICATE KEY
                // UPDATE …`): its words are conflict targets and assignments,
                // not table sources or checkable predicate columns.
                return self.consume_rest();
            }
            if paren_depth == 0
                && (t.keyword_eq("where")
                    || t.keyword_eq("on")
                    || (t.is_word()
                        && !t.ident_quoted()
                        && t.text.eq_ignore_ascii_case("prewhere")))
            {
                in_predicate = true;
                bare_ok = true;
                prev_text = Some(t.text);
                end = t.span.end;
                self.cur.advance();
                continue;
            }
            if paren_depth == 0
                && (t.keyword_eq("having")
                    || (t.is_word() && !t.ident_quoted() && t.text.eq_ignore_ascii_case("qualify")))
            {
                in_predicate = true;
                bare_ok = false;
                prev_text = Some(t.text);
                end = t.span.end;
                self.cur.advance();
                continue;
            }
            if paren_depth == 0
                && t.is_word()
                && !t.ident_quoted()
                && (t.text.eq_ignore_ascii_case("settings")
                    || t.text.eq_ignore_ascii_case("format"))
            {
                // ClickHouse trailing `SETTINGS k = v, …` and `FORMAT Name`:
                // consume to the end without treating setting/format names as
                // columns.
                self.lambda_params.clear();
                return self.consume_rest();
            }
            if paren_depth == 0
                && (t.keyword_eq("select")
                    || t.keyword_eq("group")
                    || t.keyword_eq("order")
                    || t.keyword_eq("union")
                    || t.keyword_eq("set")
                    || t.keyword_eq("limit")
                    || t.keyword_eq("offset")
                    || (t.is_word() && !t.ident_quoted() && t.text.eq_ignore_ascii_case("sample")))
            {
                in_predicate = false;
                bare_ok = false;
                prev_text = Some(t.text);
                end = t.span.end;
                self.cur.advance();
                continue;
            }
            if self.try_bind_lambda(paren_depth, prev_text) {
                prev_text = Some("->");
                end = self.cur.prev_end();
                continue;
            }
            if t.kind == TokenKind::LParen {
                if in_predicate
                    && self
                        .cur
                        .peek_n(1)
                        .map(|n| n.keyword_eq("select") || n.keyword_eq("with"))
                        .unwrap_or(false)
                {
                    // Predicate subquery: its columns belong to an inner scope.
                    self.skip_balanced_parens();
                    prev_text = None;
                    end = self.cur.prev_end();
                    continue;
                }
                if paren_depth == 0
                    && self
                        .cur
                        .peek_n(1)
                        .map(|n| n.keyword_eq("select") || n.keyword_eq("with"))
                        .unwrap_or(false)
                {
                    // Scalar subquery in SELECT/ORDER BY: harvest inner scope
                    // without leaking inner FROM/WHERE into the outer query.
                    self.scan_parenthesized_body();
                    prev_text = None;
                    end = self.cur.prev_end();
                    continue;
                }
                paren_depth += 1;
                prev_text = Some(t.text);
                end = t.span.end;
                self.cur.advance();
                continue;
            }
            if t.kind == TokenKind::RParen {
                let closing = paren_depth;
                paren_depth = paren_depth.saturating_sub(1);
                self.lambda_params.retain(|(d, _)| *d < closing);
                prev_text = Some(t.text);
                end = t.span.end;
                self.cur.advance();
                continue;
            }
            if t.kind == TokenKind::Comma && !self.lambda_params.is_empty() {
                self.lambda_params.retain(|(d, _)| *d < paren_depth);
            }
            if t.is_word()
                && is_keyword_arg_function(t.text)
                && self
                    .cur
                    .peek_n(1)
                    .map(|n| n.kind == TokenKind::LParen)
                    .unwrap_or(false)
            {
                // EXTRACT/SUBSTRING/TRIM/OVERLAY carry a FROM keyword inside
                // their argument list; scanning into it would misread the
                // argument as a table source.
                self.cur.advance();
                self.skip_balanced_parens();
                prev_text = None;
                end = self.cur.prev_end();
                continue;
            }
            if self.try_record_column_qualifier(in_predicate) {
                prev_text = None;
                end = self.cur.prev_end();
                continue;
            }
            if bare_ok && self.try_record_bare_column(prev_text) {
                prev_text = None;
                end = self.cur.prev_end();
                continue;
            }
            prev_text = Some(t.text);
            end = t.span.end;
            self.cur.advance();
        }
        self.lambda_params.clear();
        end
    }

    /// Record a bare-column candidate in a predicate, or consume a function
    /// call whole. Only fires on plain identifiers that cannot be anything
    /// else: not a qualifier or member of a dotted path, not a function name,
    /// not a special register, not the target of a cast or COLLATE.
    pub(crate) fn try_record_bare_column(&mut self, prev_text: Option<&str>) -> bool {
        let t = match self.cur.peek().copied() {
            Some(t) if matches!(t.kind, TokenKind::Ident(_)) => t,
            _ => return false,
        };
        if let Some(prev) = prev_text
            && (prev == "."
                || prev == "::"
                || prev.eq_ignore_ascii_case("collate")
                || prev.eq_ignore_ascii_case("as"))
        {
            return false;
        }
        match self.cur.peek_n(1).map(|n| n.kind) {
            // Leading part of a dotted path — the qualifier pass owns it.
            Some(TokenKind::Dot) => return false,
            // Tuple element access (`t.1`, `t.1.2`): `.1` lexes as a touching
            // Decimal number. Skip the chain so `t` is not misflagged when `t`
            // is a table alias or lambda parameter.
            Some(TokenKind::Number(NumberShape::Decimal))
                if self
                    .cur
                    .peek_n(1)
                    .is_some_and(|n| n.text.starts_with('.') && n.span.start == t.span.end) =>
            {
                let mut prev_end = t.span.end;
                self.cur.advance();
                while let Some(n) = self.cur.peek().copied() {
                    if matches!(n.kind, TokenKind::Number(NumberShape::Decimal))
                        && n.text.starts_with('.')
                        && n.span.start == prev_end
                    {
                        prev_end = n.span.end;
                        self.cur.advance();
                    } else {
                        break;
                    }
                }
                return true;
            }
            // Function call: consume the name and its argument list whole.
            // Argument identifiers are excluded on purpose — dateparts,
            // interval units, and other function-keyword arguments lex as
            // identifiers and would be unfixable false positives.
            Some(TokenKind::LParen) => {
                self.cur.advance();
                self.skip_balanced_parens();
                return true;
            }
            _ => {}
        }
        // Special registers that lex as identifiers on some dialects, plus
        // ClickHouse scalar CTE aliases and lambda parameters.
        let ident = t.ident_text();
        if self.is_bound_local(&ident) {
            self.cur.advance();
            return true;
        }
        let mut buf = [0u8; 24];
        if let Some(lower) = ascii_lower_bytes(&ident, &mut buf)
            && matches!(
                lower,
                b"current_timestamp"
                    | b"current_date"
                    | b"current_time"
                    | b"current_user"
                    | b"session_user"
                    | b"system_user"
                    | b"sysdate"
                    | b"getdate"
                    | b"rownum"
            )
        {
            self.cur.advance();
            return true;
        }
        self.references.push(SymbolUse {
            reference: ObjectRef::new(
                None,
                None,
                SqlName::new(ident, self.dialect, t.ident_quoted()),
            ),
            use_kind: UseKind::ColumnBare,
            span: self.span(t.span),
            via_alias: None,
            statement_index: 0,
            in_predicate: true,
        });
        self.cur.advance();
        true
    }

    /// Parse `WITH [RECURSIVE] name [(cols)] AS (body) [, …] <statement>`,
    /// plus ClickHouse scalar CTEs `WITH <expr> AS <alias> [, …] <statement>`.
    /// CTE bodies are harvested (table sources + qualified columns) without
    /// being structured; the trailing statement parses normally. A second
    /// leading WITH (never valid SQL) is consumed opaquely instead of
    /// recursing, so hostile input cannot grow the stack.
    pub(crate) fn parse_with(&mut self) -> Option<StatementNode> {
        let start = self.cur.peek().map(|t| t.span.start).unwrap_or(0);
        self.cur.advance(); // with
        self.cur.eat_keyword("recursive");
        loop {
            if self.try_parse_table_cte() || self.try_parse_scalar_cte() {
                if self
                    .cur
                    .peek()
                    .map(|t| t.kind == TokenKind::Comma)
                    .unwrap_or(false)
                {
                    self.cur.advance();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        if self
            .cur
            .peek()
            .map(|t| t.text.eq_ignore_ascii_case("with"))
            .unwrap_or(false)
        {
            let end = self.consume_rest();
            return Some(StatementNode::Opaque {
                span: self.span(Span::new(start, end)),
                head: "with".into(),
            });
        }
        match self.parse_statement() {
            Some(node) => Some(node),
            None => Some(StatementNode::Opaque {
                span: self.span(Span::new(start, self.cur.prev_end())),
                head: "with".into(),
            }),
        }
    }

    /// Try to parse a standard table CTE `name [(cols)] AS [[NOT] MATERIALIZED] (body)`.
    fn try_parse_table_cte(&mut self) -> bool {
        let Some(name_tok) = self.cur.peek().copied() else {
            return false;
        };
        if !matches!(name_tok.kind, TokenKind::Ident(_)) {
            return false;
        }
        // Look ahead without advancing to confirm `AS [(NOT)? MATERIALIZED] (`.
        let mut k = 1usize;
        if self.cur.peek_n(k).map(|t| t.kind) == Some(TokenKind::LParen) {
            let mut depth = 1usize;
            k += 1;
            while depth > 0 {
                let Some(tok) = self.cur.peek_n(k) else {
                    return false;
                };
                match tok.kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => depth -= 1,
                    _ => {}
                }
                k += 1;
            }
        }
        if !self.cur.peek_n(k).is_some_and(|t| t.keyword_eq("as")) {
            return false;
        }
        k += 1;
        if self
            .cur
            .peek_n(k)
            .is_some_and(|t| t.text.eq_ignore_ascii_case("not"))
        {
            k += 1;
        }
        if self
            .cur
            .peek_n(k)
            .is_some_and(|t| t.text.eq_ignore_ascii_case("materialized"))
        {
            k += 1;
        }
        // Standard CTE requires a `(` body (or incomplete EOF while typing `WITH c AS`).
        let is_table_cte = match self.cur.peek_n(k) {
            Some(t) => t.kind == TokenKind::LParen,
            None => true,
        };
        if !is_table_cte {
            return false;
        }

        self.cur.advance(); // name
        let name = name_tok.ident_text().to_string();
        let mut columns = Vec::new();
        if self
            .cur
            .peek()
            .map(|t| t.kind == TokenKind::LParen)
            .unwrap_or(false)
        {
            self.cur.advance();
            while let Some(t) = self.cur.peek().copied() {
                match t.kind {
                    TokenKind::RParen => {
                        self.cur.advance();
                        break;
                    }
                    TokenKind::Comma => {
                        self.cur.advance();
                    }
                    _ if t.is_word() => {
                        columns.push(t.ident_text().to_string());
                        self.cur.advance();
                    }
                    _ => {
                        self.cur.advance();
                    }
                }
            }
        }
        self.cur.eat_keyword("as");
        if self
            .cur
            .peek()
            .is_some_and(|t| t.text.eq_ignore_ascii_case("not"))
        {
            self.cur.advance();
        }
        if self
            .cur
            .peek()
            .is_some_and(|t| t.text.eq_ignore_ascii_case("materialized"))
        {
            self.cur.advance();
        }
        if self
            .cur
            .peek()
            .map(|t| t.kind == TokenKind::LParen)
            .unwrap_or(false)
        {
            self.scan_parenthesized_body();
        }
        self.ctes.push(CteDef {
            name,
            columns,
            span: self.span(name_tok.span),
            statement_index: 0,
        });
        true
    }

    /// Try to parse a ClickHouse scalar CTE `<expr> AS <alias>`, followed by
    /// `,` or the main statement head (`SELECT`, `INSERT`, …).
    fn try_parse_scalar_cte(&mut self) -> bool {
        let mut k = 0usize;
        let mut depth = 0usize;
        let mut as_at: Option<usize> = None;
        while let Some(t) = self.cur.peek_n(k) {
            match t.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                TokenKind::Comma if depth == 0 => return false,
                _ if depth == 0 && k > 0 && t.keyword_eq("as") => {
                    let alias_ok = self.cur.peek_n(k + 1).is_some_and(|a| a.is_word());
                    let after_ok = self.cur.peek_n(k + 2).is_none_or(|after| {
                        after.kind == TokenKind::Comma
                            || [
                                "select", "insert", "update", "delete", "merge", "replace", "with",
                            ]
                            .iter()
                            .any(|kw| after.text.eq_ignore_ascii_case(kw))
                    });
                    if alias_ok && after_ok {
                        as_at = Some(k);
                        break;
                    }
                }
                _ if depth == 0
                    && ["select", "insert", "update", "delete", "merge", "replace"]
                        .iter()
                        .any(|kw| t.text.eq_ignore_ascii_case(kw)) =>
                {
                    return false;
                }
                _ => {}
            }
            k += 1;
        }
        let Some(as_offset) = as_at else {
            return false;
        };
        let as_start = self
            .cur
            .peek_n(as_offset)
            .map(|t| t.span.start)
            .unwrap_or(usize::MAX);
        // Harvest any subquery / qualifier inside `<expr>` up to `AS`.
        while let Some(t) = self.cur.peek().copied() {
            if t.span.start >= as_start {
                break;
            }
            if t.kind == TokenKind::LParen
                && self
                    .cur
                    .peek_n(1)
                    .is_some_and(|n| n.keyword_eq("select") || n.keyword_eq("with"))
            {
                self.scan_parenthesized_body();
                continue;
            }
            if !self.try_record_column_qualifier(false) {
                self.cur.advance();
            }
        }
        if !self.cur.eat_keyword("as") {
            return false;
        }
        let Some(alias_tok) = self.cur.advance() else {
            return false;
        };
        let name = alias_tok.ident_text().to_string();
        self.scalar_ctes.push(name.clone());
        self.derived.push(DerivedSource {
            alias: name.clone(),
            columns: Vec::new(),
            statement_index: 0,
        });
        self.ctes.push(CteDef {
            name,
            columns: Vec::new(),
            span: self.span(alias_tok.span),
            statement_index: 0,
        });
        true
    }

    fn is_bound_local(&self, name: &str) -> bool {
        self.scalar_ctes
            .iter()
            .any(|s| s.eq_ignore_ascii_case(name))
            || self
                .lambda_params
                .iter()
                .any(|(_, p)| p.eq_ignore_ascii_case(name))
    }

    /// Detect ClickHouse lambda parameters `x ->` or `(x, y) ->` and bind them
    /// in `self.lambda_params` for `paren_depth`.
    fn try_bind_lambda(&mut self, paren_depth: u32, prev_text: Option<&str>) -> bool {
        let Some(first) = self.cur.peek().copied() else {
            return false;
        };
        // `(x, y) -> expr` or `() -> expr`
        if first.kind == TokenKind::LParen {
            let mut k = 1usize;
            let mut params: Vec<String> = Vec::new();
            let mut expect_ident = true;
            loop {
                let Some(tok) = self.cur.peek_n(k) else {
                    return false;
                };
                if tok.kind == TokenKind::RParen && (!expect_ident || k == 1) {
                    k += 1;
                    break;
                }
                if expect_ident && matches!(tok.kind, TokenKind::Ident(_)) {
                    params.push(tok.ident_text().to_string());
                    expect_ident = false;
                    k += 1;
                } else if !expect_ident && tok.kind == TokenKind::Comma {
                    expect_ident = true;
                    k += 1;
                } else {
                    return false;
                }
            }
            if self
                .cur
                .peek_n(k)
                .is_some_and(|op| op.kind == TokenKind::Operator && op.text == "->")
            {
                for param in params {
                    self.lambda_params.push((paren_depth, param));
                }
                for _ in 0..=k {
                    self.cur.advance();
                }
                return true;
            }
            return false;
        }
        // `x -> expr` inside an argument list or `AS x -> expr`
        if matches!(first.kind, TokenKind::Ident(_))
            && self
                .cur
                .peek_n(1)
                .is_some_and(|op| op.kind == TokenKind::Operator && op.text == "->")
            && prev_text.is_some_and(|p| p == "(" || p == "," || p.eq_ignore_ascii_case("as"))
            && !self.cur.peek_n(2).is_some_and(|rhs| {
                matches!(
                    rhs.kind,
                    TokenKind::StringLit(_) | TokenKind::ParamMarker(_)
                )
            })
        {
            self.lambda_params
                .push((paren_depth, first.ident_text().to_string()));
            self.cur.advance();
            self.cur.advance();
            return true;
        }
        false
    }

    /// Consume comma-separated `[LEFT] ARRAY JOIN expr [AS alias]` items,
    /// recording aliases as derived sources instead of catalog table sources.
    fn parse_array_join_targets(&mut self, node: &mut QueryNode) {
        loop {
            let mut depth = 0usize;
            let mut bracket_depth = 0usize;
            let mut item_tokens = 0usize;
            let mut sole_ident: Option<String> = None;
            let mut alias: Option<String> = None;
            while let Some(t) = self.cur.peek().copied() {
                if depth == 0 && bracket_depth == 0 {
                    if t.kind == TokenKind::Comma {
                        break;
                    }
                    if t.keyword_eq("as") {
                        self.cur.advance();
                        if let Some(a) = self.cur.peek().copied()
                            && a.is_word()
                        {
                            alias = Some(a.ident_text().to_string());
                            self.cur.advance();
                        }
                        break;
                    }
                    if t.is_word()
                        && !t.ident_quoted()
                        && (is_clause_keyword(t.text)
                            || (t.text.eq_ignore_ascii_case("array")
                                && self.cur.peek_n(1).is_some_and(|n| n.keyword_eq("join"))))
                    {
                        break;
                    }
                }
                match t.kind {
                    TokenKind::LParen => {
                        depth += 1;
                        sole_ident = None;
                        self.cur.advance();
                    }
                    TokenKind::RParen => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                        self.cur.advance();
                    }
                    TokenKind::Operator if t.text == "[" => {
                        bracket_depth += 1;
                        sole_ident = None;
                        self.cur.advance();
                    }
                    TokenKind::Operator if t.text == "]" => {
                        bracket_depth = bracket_depth.saturating_sub(1);
                        self.cur.advance();
                    }
                    _ => {
                        if depth == 0 && bracket_depth == 0 {
                            if self.try_record_column_qualifier(false) {
                                sole_ident = None;
                                item_tokens += 1;
                                continue;
                            }
                            if item_tokens == 0 && matches!(t.kind, TokenKind::Ident(_)) {
                                sole_ident = Some(t.ident_text().to_string());
                            } else {
                                sole_ident = None;
                            }
                            item_tokens += 1;
                        }
                        self.cur.advance();
                    }
                }
            }
            if item_tokens == 0 && alias.is_none() {
                break;
            }
            self.record_derived_source(node, alias.or(sole_ident), Vec::new());
            if self.cur.peek().is_some_and(|t| t.kind == TokenKind::Comma) {
                self.cur.advance();
            } else {
                break;
            }
        }
    }

    /// Consume a parenthesized query body (CTE or derived table), harvesting
    /// FROM/JOIN table sources and `alias.column` qualifiers at every depth
    /// with an integer depth counter — never recursion. Paren-headed sources
    /// inside the body are left to the depth counter rather than re-entered.
    pub(crate) fn scan_parenthesized_body(&mut self) {
        if !self
            .cur
            .peek()
            .map(|t| t.kind == TokenKind::LParen)
            .unwrap_or(false)
        {
            return;
        }
        let outer_lambdas = self.lambda_params.len();
        self.cur.advance();
        let mut depth: u32 = 1;
        // Depths of open paren-headed sources (`FROM (SELECT …) d`), so the
        // alias after each one's closing paren is recorded.
        let mut source_parens: Vec<u32> = Vec::new();
        let mut source_paren_next = false;
        let mut prev_text: Option<&'a str> = Some("(");
        // `MERGE t USING s` and `DELETE FROM t USING s` name a table there;
        // `JOIN … USING (id)` does not.
        let mut using_names_source = false;
        // The targets of UPDATEs, which SQL Server may name by an alias.
        let mut updated: Vec<usize> = Vec::new();
        while let Some(t) = self.cur.peek().copied() {
            if self.try_bind_lambda(depth, prev_text) {
                prev_text = Some("->");
                continue;
            }
            match t.kind {
                TokenKind::LParen => {
                    depth += 1;
                    if std::mem::take(&mut source_paren_next) {
                        source_parens.push(depth);
                    }
                    prev_text = Some("(");
                    self.cur.advance();
                }
                TokenKind::RParen => {
                    let closes_source = source_parens.last() == Some(&depth);
                    let closing = depth;
                    depth -= 1;
                    let mut idx = outer_lambdas;
                    while idx < self.lambda_params.len() {
                        if self.lambda_params[idx].0 >= closing {
                            self.lambda_params.remove(idx);
                        } else {
                            idx += 1;
                        }
                    }
                    prev_text = Some(")");
                    self.cur.advance();
                    if depth == 0 {
                        self.lambda_params.truncate(outer_lambdas);
                        self.retarget_nested_updates(&updated);
                        return;
                    }
                    if closes_source {
                        source_parens.pop();
                        let alias = self.take_source_alias();
                        let mut scratch = QueryNode::default();
                        self.record_derived_source(&mut scratch, alias, Vec::new());
                    }
                }
                TokenKind::Comma => {
                    if self.lambda_params.len() > outer_lambdas {
                        let keep_below = depth;
                        let mut idx = outer_lambdas;
                        while idx < self.lambda_params.len() {
                            if self.lambda_params[idx].0 >= keep_below {
                                self.lambda_params.remove(idx);
                            } else {
                                idx += 1;
                            }
                        }
                    }
                    prev_text = Some(",");
                    self.cur.advance();
                }
                _ if t.is_word()
                    && is_keyword_arg_function(t.text)
                    && self
                        .cur
                        .peek_n(1)
                        .map(|n| n.kind == TokenKind::LParen)
                        .unwrap_or(false) =>
                {
                    // EXTRACT/SUBSTRING/TRIM/OVERLAY: the FROM inside their
                    // argument list is not a table source. The whole group is
                    // consumed here, so the depth counter is unaffected.
                    self.cur.advance();
                    self.skip_balanced_parens();
                    prev_text = None;
                }
                _ if t.keyword_eq("join")
                    && prev_text.is_some_and(|p| p.eq_ignore_ascii_case("array")) =>
                {
                    self.cur.advance();
                    let mut scratch = QueryNode::default();
                    self.parse_array_join_targets(&mut scratch);
                    prev_text = Some("join");
                }
                // The target of a change in parentheses. DELETE names its own
                // after FROM, and is only noted for its USING.
                _ if prev_text == Some("(") && t.keyword_eq("delete") => {
                    using_names_source = true;
                    prev_text = Some(t.text);
                    self.cur.advance();
                }
                _ if matches!(prev_text, Some("(" | ")"))
                    && ["insert", "update", "merge"]
                        .iter()
                        .any(|w| t.keyword_eq(w))
                    && self.cur.peek_n(1).is_some_and(|n| n.is_word()) =>
                {
                    self.cur.advance();
                    self.cur.eat_word("into");
                    if self.dialect == Dialect::SqlServer && self.cur.eat_word("top") {
                        self.skip_balanced_parens();
                        self.cur.eat_word("percent");
                    }
                    if t.keyword_eq("update") {
                        updated.push(self.references.len());
                    }
                    prev_text = Some(t.text);
                    using_names_source = t.keyword_eq("merge");
                    self.harvest_table_source_list(false);
                }
                _ if t.keyword_eq("from")
                    || t.keyword_eq("join")
                    || (using_names_source && t.text.eq_ignore_ascii_case("using")) =>
                {
                    self.cur.advance();
                    prev_text = Some(t.text);
                    if self
                        .cur
                        .peek()
                        .map(|n| n.kind == TokenKind::LParen)
                        .unwrap_or(false)
                    {
                        // A paren-headed source here is handled by the depth
                        // counter on the next iteration.
                        source_paren_next = true;
                        continue;
                    }
                    let mut scratch = QueryNode::default();
                    self.parse_table_source_into(&mut scratch);
                }
                _ => {
                    if !self.try_record_column_qualifier(false) {
                        prev_text = Some(t.text);
                        self.cur.advance();
                    } else {
                        prev_text = None;
                    }
                }
            }
        }
        self.lambda_params.truncate(outer_lambdas);
        self.retarget_nested_updates(&updated);
    }

    /// Point the targets of UPDATEs at the table whose alias they name, like
    /// [`Self::retarget_tsql_alias`] does for one that is not in parentheses.
    fn retarget_nested_updates(&mut self, updated: &[usize]) {
        for &at in updated {
            let Some((target, later)) = self
                .references
                .get(at..)
                .and_then(|references| references.split_first())
            else {
                continue;
            };
            let mut table = TableSource {
                reference: target.reference.clone(),
                alias: target.via_alias.clone(),
                span: target.span,
            };
            let sources: Vec<TableSource> = later
                .iter()
                .filter(|used| used.use_kind == UseKind::TableSource)
                .map(|used| TableSource {
                    reference: used.reference.clone(),
                    alias: used.via_alias.clone(),
                    span: used.span,
                })
                .collect();
            self.retarget_tsql_alias(&mut table, at, &sources);
        }
    }

    /// Detect a qualified column reference `alias.column` (e.g. in SELECT/ON/
    /// WHERE) and record it as a [`UseKind::Column`] use so model validation can
    /// flag references through an undefined alias. Only a two-part
    /// `<identifier>.<member>` is recorded; a deeper path (`schema.table.col`)
    /// is a fully-qualified column and is left to object resolution. Returns
    /// `true` when it consumed the `alias.column` pair.
    pub(crate) fn try_record_column_qualifier(&mut self, in_predicate: bool) -> bool {
        let qualifier = match self.cur.peek().copied() {
            // The qualifier must be a real identifier, never a keyword.
            Some(t) if matches!(t.kind, TokenKind::Ident(_)) => t,
            _ => return false,
        };
        if self.cur.peek_n(1).map(|t| t.kind) != Some(TokenKind::Dot) {
            return false;
        }
        let member = match self.cur.peek_n(2) {
            Some(t) if t.is_word() => *t,
            _ => return false,
        };
        // `t. FROM …` while the member is still being typed: a keyword set
        // apart from the dot starts the next clause, so it must not be eaten
        // as the member (that would hide the FROM and every source after it).
        let dot_end = self.cur.peek_n(1).map(|t| t.span.end).unwrap_or(0);
        if member.kind == TokenKind::Keyword && member.span.start != dot_end {
            return false;
        }
        // A third dot means `schema.table.column`: a full path, not an alias.
        if self.cur.peek_n(3).map(|t| t.kind) == Some(TokenKind::Dot) {
            return false;
        }
        // Lambda parameter or scalar CTE (`x -> x.price`): consume without
        // recording as a table/alias column reference.
        if self.is_bound_local(&qualifier.ident_text()) {
            self.cur.advance();
            self.cur.advance();
            self.cur.advance();
            return true;
        }
        let reference = ObjectRef::new(
            None,
            Some(SqlName::new(
                qualifier.ident_text(),
                self.dialect,
                qualifier.ident_quoted(),
            )),
            SqlName::new(member.ident_text(), self.dialect, member.ident_quoted()),
        );
        self.references.push(SymbolUse {
            reference,
            use_kind: UseKind::Column,
            // Span underlines the qualifier so the squiggle lands on `t`.
            span: self.span(qualifier.span),
            via_alias: Some(qualifier.ident_text().to_string()),
            statement_index: 0,
            in_predicate,
        });
        // Consume `alias . column`.
        self.cur.advance();
        self.cur.advance();
        self.cur.advance();
        true
    }

    /// MySQL's dummy `FROM dual`: not a catalog table, but not an opaque
    /// source either — it contributes no columns, so it must neither be
    /// grounded nor switch the statement's bare-column checks off.
    fn source_ref_is_mysql_dual(&self, reference: &ObjectRef) -> bool {
        self.dialect == Dialect::MySql
            && reference.namespace.is_none()
            && reference.catalog.is_none()
            && reference.name.fold_key() == "dual"
    }

    /// After a source name was parsed: what kind of source it names. The
    /// one place that tells a catalog table from a table-valued function
    /// call (`FROM STRING_SPLIT(…)`, `FROM unnest(…)`: the name is followed
    /// by an argument list) and from MySQL's dummy `DUAL`, which contributes
    /// no columns and is neither grounded nor opaque. Consumes the argument
    /// parens of a function source so the caller can still capture a
    /// trailing alias. A T-SQL legacy table hint (`FROM t (NOLOCK)`) still
    /// counts as a table; its parens are consumed.
    pub(crate) fn source_ref_kind(&mut self, reference: &ObjectRef) -> SourceKind {
        if self.source_ref_is_mysql_dual(reference) {
            return SourceKind::Nothing;
        }
        // MySQL partition selection (`FROM t PARTITION (p0) a`) still names
        // the table; consume it so the alias after the list is captured.
        if self
            .cur
            .peek()
            .is_some_and(|t| t.is_word() && t.text.eq_ignore_ascii_case("partition"))
            && self
                .cur
                .peek_n(1)
                .is_some_and(|t| t.kind == TokenKind::LParen)
        {
            self.cur.advance();
            self.skip_balanced_parens();
            return SourceKind::Table;
        }
        if !self
            .cur
            .peek()
            .map(|t| t.kind == TokenKind::LParen)
            .unwrap_or(false)
        {
            return SourceKind::Table;
        }
        if self.dialect == Dialect::SqlServer
            && self
                .cur
                .peek_n(1)
                .map(|t| t.is_word() && is_tsql_table_hint(t.text))
                .unwrap_or(false)
        {
            self.skip_balanced_parens();
            return SourceKind::Table;
        }
        self.skip_balanced_parens();
        SourceKind::Function
    }

    /// The alias after a source: `AS name`, or a bare identifier that is not
    /// a clause keyword (or ClickHouse `ARRAY JOIN` / `FINAL`).
    fn take_source_alias(&mut self) -> Option<String> {
        // ClickHouse `FROM events FINAL AS e`: allow `FINAL` before `AS`.
        let ate_leading_final = self.cur.peek().is_some_and(|t| {
            t.is_word() && !t.ident_quoted() && t.text.eq_ignore_ascii_case("final")
        }) && {
            self.cur.advance();
            true
        };
        if self.cur.eat_keyword("as") {
            if let Some(t) = self.cur.peek().copied()
                && t.is_word()
            {
                self.cur.advance();
                // `FROM events AS e FINAL`
                if !ate_leading_final {
                    self.cur.eat_word("final");
                }
                return Some(t.ident_text().to_string());
            }
            return None;
        }
        if let Some(t) = self.cur.peek().copied()
            && matches!(t.kind, TokenKind::Ident(_))
            && !is_clause_keyword(t.text)
            && !(t.text.eq_ignore_ascii_case("array")
                && self.cur.peek_n(1).is_some_and(|n| n.keyword_eq("join")))
            && !(matches!(
                t.text.to_ascii_lowercase().as_str(),
                "any" | "anti" | "semi"
            ) && self.cur.peek_n(1).is_some_and(|n| {
                n.keyword_eq("join")
                    || n.keyword_eq("left")
                    || n.keyword_eq("right")
                    || n.keyword_eq("inner")
            }))
        {
            self.cur.advance();
            if !ate_leading_final {
                self.cur.eat_word("final");
            }
            return Some(t.ident_text().to_string());
        }
        None
    }

    /// One table source plus any `PIVOT (…)` / `UNPIVOT [INCLUDE|EXCLUDE
    /// NULLS] (…)` applied to it. A pivot replaces the source's columns with
    /// new ones the catalog never saw, so it is recorded as an opaque source.
    fn parse_source_with_operators(&mut self, node: &mut QueryNode) {
        self.parse_table_source_into(node);
        loop {
            let is_operator = self
                .cur
                .peek()
                .map(|t| {
                    t.is_word()
                        && !t.ident_quoted()
                        && (t.text.eq_ignore_ascii_case("pivot")
                            || t.text.eq_ignore_ascii_case("unpivot"))
                })
                .unwrap_or(false);
            if !is_operator {
                return;
            }
            let mut ahead = 1;
            if self
                .cur
                .peek_n(1)
                .map(|t| {
                    t.text.eq_ignore_ascii_case("include") || t.text.eq_ignore_ascii_case("exclude")
                })
                .unwrap_or(false)
            {
                ahead = 3;
            }
            if self.cur.peek_n(ahead).map(|t| t.kind) != Some(TokenKind::LParen) {
                return;
            }
            for _ in 0..ahead {
                self.cur.advance();
            }
            self.skip_balanced_parens();
            let alias = self.take_source_alias();
            self.record_derived_source(node, alias, Vec::new());
        }
    }

    /// Record a source whose columns no catalog object describes: on the
    /// statement node (so per-statement checks stay conservative) and, when
    /// aliased, tree-wide (so the alias counts as a defined qualifier even
    /// inside a CTE or derived-table body).
    fn record_derived_source(
        &mut self,
        node: &mut QueryNode,
        alias: Option<String>,
        columns: Vec<String>,
    ) {
        if let Some(alias) = alias.as_deref().filter(|a| !a.is_empty()) {
            self.derived.push(DerivedSource {
                alias: alias.to_string(),
                columns,
                statement_index: 0,
            });
        }
        node.derived_aliases.push(alias.unwrap_or_default());
    }

    /// T-SQL (SQL Server 2025) `VECTOR_SEARCH(…)` in source position.
    fn source_ref_is_vector_search(&self, reference: &ObjectRef) -> bool {
        self.dialect == Dialect::SqlServer
            && reference.namespace.is_none()
            && reference.catalog.is_none()
            && reference
                .name
                .spelling()
                .eq_ignore_ascii_case("vector_search")
            && self.cur.peek().is_some_and(|t| t.kind == TokenKind::LParen)
    }

    /// `VECTOR_SEARCH(TABLE = object [AS t], COLUMN = …, SIMILAR_TO = …,
    /// METRIC = …[, TOP_N = k]) [AS r] [WITH (FORCE_ANN_ONLY)]`, with the
    /// cursor on the opening paren. The searched table is an ordinary table
    /// source under its own alias, which stays in scope for the outer query;
    /// the result alias exposes only the `distance` column (Microsoft Learn,
    /// "VECTOR_SEARCH (Transact-SQL)": base-table columns are read through
    /// the inner alias, never through the result alias).
    fn parse_vector_search_into(&mut self, node: &mut QueryNode) {
        self.cur.advance(); // (
        let mut inner: Option<(ObjectRef, Span, Option<String>)> = None;
        let mut depth = 1usize;
        while let Some(t) = self.cur.peek().copied() {
            match t.kind {
                TokenKind::LParen => {
                    depth += 1;
                    self.cur.advance();
                }
                TokenKind::RParen => {
                    depth -= 1;
                    self.cur.advance();
                    if depth == 0 {
                        break;
                    }
                }
                _ if depth == 1
                    && inner.is_none()
                    && t.is_word()
                    && t.text.eq_ignore_ascii_case("table")
                    && self.cur.peek_n(1).is_some_and(|n| n.text == "=") =>
                {
                    self.cur.advance();
                    self.cur.advance();
                    if let Some((reference, span)) = self.parse_object_ref() {
                        let alias = self.take_source_alias();
                        inner = Some((reference, span, alias));
                    }
                }
                _ => {
                    // `SIMILAR_TO = q.embedding` may read an outer source.
                    if !self.try_record_column_qualifier(false) {
                        self.cur.advance();
                    }
                }
            }
        }
        let alias = self.take_source_alias();
        // `… AS r WITH (FORCE_ANN_ONLY)`: a hint on the result.
        if self.cur.peek().is_some_and(|t| t.keyword_eq("with"))
            && self
                .cur
                .peek_n(1)
                .is_some_and(|t| t.kind == TokenKind::LParen)
        {
            self.cur.advance();
            self.skip_balanced_parens();
        }
        if let Some((reference, span, inner_alias)) = inner {
            self.references.push(SymbolUse {
                reference: reference.clone(),
                use_kind: UseKind::TableSource,
                span,
                via_alias: inner_alias.clone(),
                statement_index: 0,
                in_predicate: false,
            });
            node.tables.push(TableSource {
                reference,
                alias: inner_alias,
                span,
            });
        }
        self.record_derived_source(node, alias, vec!["distance".to_string()]);
    }

    pub(crate) fn parse_table_source_into(&mut self, node: &mut QueryNode) {
        // PG source modifiers, not source names: `FROM ONLY t`,
        // `JOIN LATERAL (…)`.
        while self.cur.eat_keyword("only") || self.cur.eat_keyword("lateral") {}
        // Derived-table source: harvest the body's own sources and qualifiers,
        // then capture the alias so validation knows an opaque source exists.
        if self
            .cur
            .peek()
            .map(|t| t.kind == TokenKind::LParen)
            .unwrap_or(false)
        {
            self.scan_parenthesized_body();
            // PostgreSQL 16+ allows the subquery without an alias; it is
            // just as opaque, so it is recorded either way.
            let alias = self.take_source_alias();
            self.record_derived_source(node, alias, Vec::new());
            return;
        }
        if let Some((reference, span)) = self.parse_object_ref() {
            if self.source_ref_is_vector_search(&reference) {
                self.parse_vector_search_into(node);
                return;
            }
            let kind = self.source_ref_kind(&reference);
            if kind == SourceKind::Nothing {
                self.take_source_alias();
                return;
            }
            let is_table = kind == SourceKind::Table;
            if !is_table
                && self.dialect == Dialect::SqlServer
                && self
                    .cur
                    .peek()
                    .map(|t| t.keyword_eq("with"))
                    .unwrap_or(false)
                && self
                    .cur
                    .peek_n(1)
                    .map(|t| t.kind == TokenKind::LParen)
                    .unwrap_or(false)
            {
                // `OPENJSON(…) WITH (name type path, …)` / `OPENXML(…) WITH
                // (…)`: the column schema the function returns.
                self.cur.advance();
                self.skip_balanced_parens();
            }
            let alias = self.take_source_alias();
            if !is_table {
                // A function source marks an opaque source, alias or not, so
                // per-statement checks stay conservative.
                self.record_derived_source(node, alias, Vec::new());
                return;
            }
            self.references.push(SymbolUse {
                reference: reference.clone(),
                use_kind: UseKind::TableSource,
                span,
                via_alias: alias.clone(),
                statement_index: 0,
                in_predicate: false,
            });
            node.tables.push(TableSource {
                reference,
                alias,
                span,
            });
        }
    }

    /// Tolerant scan of a routine body (`CREATE PROCEDURE/FUNCTION ... AS
    /// <body>`) that records `TableSource` references for every
    /// `FROM/JOIN/INTO/UPDATE <target> [AS alias | alias]` it encounters. A
    /// routine body may contain control flow (IF/WHILE/BEGIN/END/DECLARE/SET/
    /// RETURN) and statements the parser cannot fully model, so this
    /// deliberately does not structure inner statements — it only harvests the
    /// references IntelliSense needs to resolve in-scope columns and
    /// `alias.column` qualifiers. Returns the end offset of the consumed body,
    /// matching the `consume_rest` contract it replaces. Mirrors
    /// `parse_table_source_into`'s alias logic so aliases resolve identically.
    pub(crate) fn harvest_routine_body(&mut self) -> usize {
        let mut end = self.cur.prev_end();
        // The last word token seen, reset at semicolons. Several
        // keywords introduce a table source only in some contexts, and the
        // preceding word tells them apart: `FOR UPDATE`, `ON UPDATE CASCADE`,
        // and `ON DUPLICATE KEY UPDATE` take no table; `FETCH … FROM` names a
        // cursor, not a table.
        let mut prev: Option<&'a str> = None;
        // USING names a table source only inside MERGE/DELETE; elsewhere it
        // introduces an index method (`CREATE INDEX … USING btree`) or a
        // conversion expression (`ALTER … TYPE … USING expr`).
        let mut using_names_source = false;
        let mut buf = [0u8; 24];
        while let Some(&t) = self.cur.peek() {
            let lower = ascii_lower_bytes(t.text, &mut buf);
            let introduces = match lower {
                Some(b"from") => !prev.is_some_and(|p| {
                    let mut pbuf = [0u8; 24];
                    matches!(
                        ascii_lower_bytes(p, &mut pbuf),
                        Some(
                            b"fetch"
                                | b"next"
                                | b"prior"
                                | b"first"
                                | b"last"
                                | b"absolute"
                                | b"relative"
                        )
                    )
                }),
                Some(b"join") => !prev.is_some_and(|p| p.eq_ignore_ascii_case("array")),
                Some(b"into") => true,
                Some(b"update") => !prev.is_some_and(|p| {
                    p.eq_ignore_ascii_case("on")
                        || p.eq_ignore_ascii_case("for")
                        || p.eq_ignore_ascii_case("key")
                }),
                Some(b"merge") => true,
                Some(b"using") => using_names_source,
                _ => false,
            };
            if introduces {
                self.cur.advance();
                match lower {
                    Some(b"merge") => {
                        using_names_source = true;
                        // `MERGE [INTO] <target>`: eat the optional INTO so
                        // the target isn't harvested twice.
                        self.cur.eat_keyword("into");
                    }
                    // `UPDATE STATISTICS <table>`: the table follows.
                    Some(b"update") => {
                        if self.dialect == Dialect::SqlServer {
                            self.cur.eat_word("statistics");
                        }
                    }
                    // MySQL `SELECT … INTO OUTFILE/DUMPFILE '…'` writes a
                    // file, not a table.
                    Some(b"into")
                        if self
                            .cur
                            .peek()
                            .map(|n| {
                                n.text.eq_ignore_ascii_case("outfile")
                                    || n.text.eq_ignore_ascii_case("dumpfile")
                            })
                            .unwrap_or(false) =>
                    {
                        prev = Some(t.text);
                        continue;
                    }
                    _ => {}
                }
                // Only FROM/JOIN/USING positions can name a table-valued
                // function; after INTO/UPDATE/MERGE a following `(` is a
                // column list, not an argument list.
                let allow_function_sources = matches!(lower, Some(b"from" | b"join" | b"using"));
                self.harvest_table_source_list(allow_function_sources);
                prev = Some(t.text);
                if let Some(&n) = self.cur.peek() {
                    end = n.span.end;
                }
                continue;
            }
            match lower {
                Some(b"delete") => using_names_source = true,
                // A new DDL statement leaves the MERGE/DELETE USING context
                // even without a terminating semicolon.
                Some(b"create" | b"alter") => using_names_source = false,
                _ => {}
            }
            if t.kind == TokenKind::Semicolon {
                using_names_source = false;
                prev = None;
            } else if t.is_word() {
                prev = Some(t.text);
            }
            if let Some(at) = self.cur.advance() {
                end = at.span.end;
            }
        }
        end
    }

    /// Harvest one table source and any comma-joined siblings following a
    /// FROM/JOIN/INTO/UPDATE keyword, recording a `TableSource` reference with
    /// its alias. A leading `(` is a subquery source and is skipped (balanced
    /// parens); a non-object token ends the list.
    pub(crate) fn harvest_table_source_list(&mut self, allow_function_sources: bool) {
        loop {
            // PG source modifiers: `FROM ONLY t`, `JOIN LATERAL (…)`.
            while self.cur.eat_keyword("only") || self.cur.eat_keyword("lateral") {}
            if self
                .cur
                .peek()
                .map(|t| t.kind == TokenKind::LParen)
                .unwrap_or(false)
            {
                self.skip_balanced_parens();
            } else if self
                .cur
                .peek()
                .map(|t| t.is_word() && !t.ident_quoted() && is_clause_keyword(t.text))
                .unwrap_or(false)
            {
                // No table follows: MERGE's `WHEN MATCHED THEN UPDATE SET …`
                // puts a clause keyword right after UPDATE. Harvesting it
                // would ground `SET` as a table name and flag it unknown.
                return;
            } else if let Some((reference, span)) = self.parse_object_ref() {
                // After INTO/UPDATE/MERGE a `(` is a column list, so only the
                // FROM/JOIN/USING positions ask about function sources; MySQL's
                // `dual` is never a catalog table in either.
                let is_table = if allow_function_sources {
                    self.source_ref_kind(&reference) == SourceKind::Table
                } else {
                    !self.source_ref_is_mysql_dual(&reference)
                };
                let mut alias = None;
                if self.cur.eat_keyword("as") {
                    if let Some(t) = self.cur.peek().copied()
                        && t.is_word()
                    {
                        alias = Some(t.ident_text().to_string());
                        self.cur.advance();
                    }
                } else if let Some(t) = self.cur.peek().copied()
                    && matches!(t.kind, TokenKind::Ident(_))
                    && !is_clause_keyword(t.text)
                    && !(t.text.eq_ignore_ascii_case("array")
                        && self.cur.peek_n(1).is_some_and(|n| n.keyword_eq("join")))
                {
                    alias = Some(t.ident_text().to_string());
                    self.cur.advance();
                }
                if is_table {
                    self.references.push(SymbolUse {
                        reference: reference.clone(),
                        use_kind: UseKind::TableSource,
                        span,
                        via_alias: alias,
                        statement_index: 0,
                        in_predicate: false,
                    });
                }
            } else {
                return;
            }
            if self
                .cur
                .peek()
                .map(|t| t.kind == TokenKind::Comma)
                .unwrap_or(false)
            {
                self.cur.advance();
                continue;
            }
            return;
        }
    }
}
