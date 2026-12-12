//! Recursive-descent parser for the supported `SELECT` subset.

use super::ast::*;
use super::lexer::{Tk, Tok, kw};
use super::types::{Span, UnsupportedKind};

const RESERVED: &[&str] = &[
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "CROSS",
    "ON",
    "AS",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "LIMIT",
    "OFFSET",
    "FETCH",
    "SELECT",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS",
    "LIKE",
    "BETWEEN",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "ASC",
    "DESC",
    "BY",
    "TOP",
    "DISTINCT",
    "NULL",
    "WITH",
    "APPLY",
    "INTO",
    "OPTION",
    "FOR",
    "WINDOW",
    "ESCAPE",
    "ALL",
];

fn is_reserved(t: &Tok) -> bool {
    t.kind == Tk::Word && RESERVED.iter().any(|r| t.text.eq_ignore_ascii_case(r))
}

pub(super) struct Parser<'a> {
    pub(super) t: &'a [Tok],
    pub(super) p: usize,
    pub(super) depth: usize,
    pub(super) len: usize,
}

impl<'a> Parser<'a> {
    pub(super) fn peek(&self) -> Option<&'a Tok> {
        self.t.get(self.p)
    }
    fn peek_at(&self, n: usize) -> Option<&'a Tok> {
        self.t.get(self.p + n)
    }
    pub(super) fn here(&self) -> Span {
        self.peek()
            .map_or(Span::new(self.len, self.len), |t| t.span)
    }
    pub(super) fn err(&self) -> PErr {
        (UnsupportedKind::Syntax, self.here())
    }
    fn prev_end(&self) -> usize {
        self.p
            .checked_sub(1)
            .and_then(|i| self.t.get(i))
            .map_or(0, |t| t.span.end)
    }
    fn is_kw(&self, w: &str) -> bool {
        self.peek().is_some_and(|t| kw(t, w))
    }
    fn eat_kw(&mut self, w: &str) -> bool {
        let hit = self.is_kw(w);
        if hit {
            self.p += 1;
        }
        hit
    }
    fn expect_kw(&mut self, w: &str) -> PResult<Span> {
        let s = self.here();
        if self.eat_kw(w) {
            Ok(s)
        } else {
            Err(self.err())
        }
    }
    pub(super) fn is(&self, k: Tk) -> bool {
        self.peek().is_some_and(|t| t.kind == k)
    }
    fn eat(&mut self, k: Tk) -> Option<Span> {
        let s = self.here();
        if self.is(k) {
            self.p += 1;
            Some(s)
        } else {
            None
        }
    }
    fn expect(&mut self, k: Tk) -> PResult<Span> {
        self.eat(k).ok_or_else(|| self.err())
    }
    fn is_op(&self, op: &str) -> bool {
        self.peek()
            .is_some_and(|t| t.kind == Tk::Op && t.text == op)
    }
    fn eat_op(&mut self, op: &str) -> bool {
        let hit = self.is_op(op);
        if hit {
            self.p += 1;
        }
        hit
    }
    fn ident(&mut self) -> PResult<String> {
        match self.peek() {
            Some(t) if t.kind == Tk::QIdent || (t.kind == Tk::Word && !is_reserved(t)) => {
                self.p += 1;
                Ok(t.text.clone())
            }
            _ => Err(self.err()),
        }
    }
    pub(super) fn integer(&mut self) -> PResult<u64> {
        match self.peek() {
            Some(t) if t.kind == Tk::Number => {
                let n = t
                    .text
                    .parse()
                    .map_err(|_| (UnsupportedKind::Syntax, t.span))?;
                self.p += 1;
                Ok(n)
            }
            _ => Err(self.err()),
        }
    }
    fn enter(&mut self) -> PResult<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err((UnsupportedKind::TooComplex, self.here()))
        } else {
            Ok(())
        }
    }

    pub(super) fn query(&mut self) -> PResult<Query> {
        let sel = self.expect_kw("SELECT")?;
        let mut distinct = false;
        if self.eat_kw("DISTINCT") {
            distinct = true;
        } else {
            self.eat_kw("ALL");
        }
        let mut top = None;
        if self.is_kw("TOP") {
            let s = self.here();
            self.p += 1;
            let n = if self.eat(Tk::LParen).is_some() {
                let n = self.integer()?;
                self.expect(Tk::RParen)?;
                n
            } else {
                self.integer()?
            };
            if self.is_kw("PERCENT")
                || (self.is_kw("WITH") && self.peek_at(1).is_some_and(|t| kw(t, "TIES")))
            {
                return Err((UnsupportedKind::TopPercentOrTies, s.to(self.here())));
            }
            top = Some((n, Span::new(s.start, self.prev_end())));
        }
        let mut items = Vec::new();
        loop {
            items.push(self.item()?);
            if self.eat(Tk::Comma).is_none() {
                break;
            }
        }
        let select_span = Span::new(sel.start, self.prev_end());
        if !self.is_kw("FROM") {
            if self.peek().is_none() || self.is(Tk::Semi) {
                return Err((UnsupportedKind::MissingFrom, select_span));
            }
            return Err(self.err());
        }
        self.p += 1;
        let from = self.table()?;
        let mut joins = Vec::new();
        loop {
            let s = self.here();
            let kind = if self.eat_kw("JOIN") {
                JoinKind::Inner
            } else if self.is_kw("INNER") {
                self.p += 1;
                self.expect_kw("JOIN")?;
                JoinKind::Inner
            } else if self.is_kw("LEFT") || self.is_kw("RIGHT") || self.is_kw("FULL") {
                let k = match self.peek().map(|t| t.text.to_ascii_uppercase()).as_deref() {
                    Some("LEFT") => JoinKind::Left,
                    Some("RIGHT") => JoinKind::Right,
                    _ => JoinKind::Full,
                };
                self.p += 1;
                self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                k
            } else if self.is_kw("CROSS")
                || (self.is_kw("OUTER") && self.peek_at(1).is_some_and(|t| kw(t, "APPLY")))
            {
                return Err((
                    UnsupportedKind::CrossJoinOrApply,
                    s.to(self.peek_at(1).map_or(s, |t| t.span)),
                ));
            } else if self.is(Tk::Comma) {
                return Err((UnsupportedKind::ImplicitJoin, s));
            } else {
                break;
            };
            let table = self.table()?;
            self.expect_kw("ON")?;
            let on = self.expr()?;
            joins.push(Join {
                kind,
                table,
                span: Span::new(s.start, on.span.end),
                on,
            });
        }
        let mut where_ = None;
        if self.is_kw("WHERE") {
            let s = self.here();
            self.p += 1;
            let e = self.expr()?;
            let span = s.to(e.span);
            where_ = Some((e, span));
        }
        let mut group_by = None;
        if self.is_kw("GROUP") {
            let s = self.here();
            self.p += 1;
            self.expect_kw("BY")?;
            let mut list = Vec::new();
            loop {
                list.push(self.expr()?);
                if self.eat(Tk::Comma).is_none() {
                    break;
                }
            }
            group_by = Some((list, Span::new(s.start, self.prev_end())));
        }
        let mut having = None;
        if self.is_kw("HAVING") {
            let s = self.here();
            self.p += 1;
            let e = self.expr()?;
            let span = s.to(e.span);
            having = Some((e, span));
        }
        let mut order_by = None;
        if self.is_kw("ORDER") {
            let s = self.here();
            self.p += 1;
            self.expect_kw("BY")?;
            let mut list = Vec::new();
            loop {
                let e = self.expr()?;
                let dir = if self.eat_kw("ASC") {
                    Some(SortDir::Asc)
                } else if self.eat_kw("DESC") {
                    Some(SortDir::Desc)
                } else {
                    None
                };
                list.push(OrderTerm { e, dir });
                if self.eat(Tk::Comma).is_none() {
                    break;
                }
            }
            order_by = Some((list, Span::new(s.start, self.prev_end())));
        }
        let mut limit = None;
        if self.is_kw("LIMIT") {
            let s = self.here();
            self.p += 1;
            let n = self.integer()?;
            limit = Some((n, Span::new(s.start, self.prev_end())));
        }
        if self.is_kw("OFFSET") || self.is_kw("FETCH") {
            let s = self.here();
            return Err((
                UnsupportedKind::Offset,
                Span::new(s.start, self.t.last().map_or(s.end, |t| t.span.end)),
            ));
        }
        while self.eat(Tk::Semi).is_some() {}
        if self.peek().is_some() {
            return Err(self.err());
        }
        if top.is_some() && limit.is_some() {
            return Err((UnsupportedKind::Syntax, limit.map_or(sel, |l| l.1)));
        }
        Ok(Query {
            distinct,
            top,
            items,
            select_span,
            from,
            joins,
            where_,
            group_by,
            having,
            order_by,
            limit,
        })
    }

    pub(super) fn item(&mut self) -> PResult<Item> {
        let s = self.here();
        if self.eat_op("*") {
            return Ok(Item::Star(None, s));
        }
        let qualified_star = matches!(self.peek().map(|t| t.kind), Some(Tk::Word | Tk::QIdent))
            && self.peek_at(1).is_some_and(|t| t.kind == Tk::Dot)
            && self
                .peek_at(2)
                .is_some_and(|t| t.kind == Tk::Op && t.text == "*");
        if qualified_star {
            let q = self.peek().map(|t| t.text.clone());
            self.p += 3;
            return Ok(Item::Star(q, Span::new(s.start, self.prev_end())));
        }
        let e = self.expr()?;
        // T-SQL's `alias = expr` form. A select item is never a boolean in
        // T-SQL, so a top-level `name = …` can only be naming the column.
        let mut named = None;
        let e = match e {
            Expr {
                kind: ExprKind::Cmp(CmpOp::Eq, l, r),
                span,
            } => match *l {
                Expr {
                    kind: ExprKind::Column { qual: None, name },
                    ..
                } => {
                    named = Some(name);
                    *r
                }
                l => Expr {
                    kind: ExprKind::Cmp(CmpOp::Eq, Box::new(l), r),
                    span,
                },
            },
            e => e,
        };
        if named.is_some() {
            return Ok(Item::Expr { e, alias: named });
        }
        let alias = if self.eat_kw("AS") {
            if let Some(t) = self.peek().filter(|t| t.kind == Tk::Str) {
                self.p += 1;
                Some(t.text.clone())
            } else {
                Some(self.ident()?)
            }
        } else if self
            .peek()
            .is_some_and(|t| t.kind == Tk::QIdent || (t.kind == Tk::Word && !is_reserved(t)))
        {
            Some(self.ident()?)
        } else {
            None
        };
        Ok(Item::Expr { e, alias })
    }

    pub(super) fn table(&mut self) -> PResult<TableRef> {
        let s = self.here();
        if self.is(Tk::LParen) {
            let kind = if self.peek_at(1).is_some_and(|t| kw(t, "SELECT")) {
                UnsupportedKind::Subquery
            } else {
                UnsupportedKind::Syntax
            };
            return Err((kind, s));
        }
        let mut parts = vec![self.ident()?];
        while self.eat(Tk::Dot).is_some() {
            parts.push(self.ident()?);
        }
        if self.is(Tk::LParen) {
            // Table-valued function.
            return Err((UnsupportedKind::Function, s.to(self.here())));
        }
        let name_end = self.prev_end();
        let database_dropped = parts.len() > 2;
        let qualifier_dropped = parts.len() == 2 && !parts[0].eq_ignore_ascii_case("dbo");
        let name = parts.pop().unwrap_or_default();
        let hint = |p: &Self| p.is_kw("WITH") && p.peek_at(1).is_some_and(|t| t.kind == Tk::LParen);
        if hint(self) {
            return Err((UnsupportedKind::TableHint, self.here()));
        }
        let has_alias = self.eat_kw("AS")
            || self
                .peek()
                .is_some_and(|t| t.kind == Tk::QIdent || (t.kind == Tk::Word && !is_reserved(t)));
        let alias = if has_alias { Some(self.ident()?) } else { None };
        if hint(self) {
            return Err((UnsupportedKind::TableHint, self.here()));
        }
        Ok(TableRef {
            name,
            qualifier_dropped,
            database_dropped,
            alias,
            span: Span::new(s.start, self.prev_end().max(name_end)),
        })
    }

    pub(super) fn expr(&mut self) -> PResult<Expr> {
        self.enter()?;
        let mut terms = vec![self.and_expr()?];
        while self.eat_kw("OR") {
            terms.push(self.and_expr()?);
        }
        self.depth -= 1;
        Ok(n_ary(terms, ExprKind::Or))
    }

    fn and_expr(&mut self) -> PResult<Expr> {
        let mut terms = vec![self.not_expr()?];
        while self.eat_kw("AND") {
            terms.push(self.not_expr()?);
        }
        Ok(n_ary(terms, ExprKind::And))
    }

    fn not_expr(&mut self) -> PResult<Expr> {
        let s = self.here();
        if self.eat_kw("NOT") {
            self.enter()?;
            let e = self.not_expr()?;
            self.depth -= 1;
            let span = s.to(e.span);
            return Ok(Expr {
                kind: ExprKind::Not(Box::new(e)),
                span,
            });
        }
        self.predicate()
    }

    fn predicate(&mut self) -> PResult<Expr> {
        let l = self.additive()?;
        let cmp = match self.peek() {
            Some(t) if t.kind == Tk::Op => match t.text.as_str() {
                "=" => Some(CmpOp::Eq),
                "<>" | "!=" => Some(CmpOp::Ne),
                "<" => Some(CmpOp::Lt),
                "<=" | "!>" => Some(CmpOp::Le),
                ">" => Some(CmpOp::Gt),
                ">=" | "!<" => Some(CmpOp::Ge),
                _ => None,
            },
            _ => None,
        };
        if let Some(op) = cmp {
            self.p += 1;
            let r = self.additive()?;
            let span = l.span.to(r.span);
            return Ok(Expr {
                kind: ExprKind::Cmp(op, Box::new(l), Box::new(r)),
                span,
            });
        }
        let neg = self.is_kw("NOT")
            && self
                .peek_at(1)
                .is_some_and(|t| kw(t, "IN") || kw(t, "BETWEEN") || kw(t, "LIKE"));
        if neg {
            self.p += 1;
        }
        if self.eat_kw("IN") {
            self.expect(Tk::LParen)?;
            let mut list = Vec::new();
            loop {
                list.push(self.additive()?);
                if self.eat(Tk::Comma).is_none() {
                    break;
                }
            }
            let end = self.expect(Tk::RParen)?;
            return Ok(Expr {
                span: l.span.to(end),
                kind: ExprKind::In {
                    e: Box::new(l),
                    list,
                    neg,
                },
            });
        }
        if self.eat_kw("BETWEEN") {
            let lo = self.additive()?;
            self.expect_kw("AND")?;
            let hi = self.additive()?;
            return Ok(Expr {
                span: l.span.to(hi.span),
                kind: ExprKind::Between {
                    e: Box::new(l),
                    lo: Box::new(lo),
                    hi: Box::new(hi),
                    neg,
                },
            });
        }
        if self.eat_kw("LIKE") {
            let pat = self.additive()?;
            if self.is_kw("ESCAPE") {
                return Err((UnsupportedKind::LikePattern, pat.span.to(self.here())));
            }
            return Ok(Expr {
                span: l.span.to(pat.span),
                kind: ExprKind::Like {
                    e: Box::new(l),
                    pat: Box::new(pat),
                    neg,
                },
            });
        }
        if self.eat_kw("IS") {
            let neg = self.eat_kw("NOT");
            let end = self.expect_kw("NULL")?;
            return Ok(Expr {
                span: l.span.to(end),
                kind: ExprKind::IsNull {
                    e: Box::new(l),
                    neg,
                },
            });
        }
        Ok(l)
    }

    fn additive(&mut self) -> PResult<Expr> {
        let base = self.depth;
        let mut l = self.multiplicative()?;
        loop {
            let op = if self.eat_op("+") {
                BinOp::Add
            } else if self.eat_op("-") {
                BinOp::Sub
            } else {
                break;
            };
            self.enter()?;
            let r = self.multiplicative()?;
            let span = l.span.to(r.span);
            l = Expr {
                kind: ExprKind::Bin(op, Box::new(l), Box::new(r)),
                span,
            };
        }
        if self.is_op("&")
            || self.is_op("|")
            || self.is_op("^")
            || self.is_op("||")
            || self.is_op("::")
        {
            return Err(self.err());
        }
        self.depth = base;
        Ok(l)
    }

    fn multiplicative(&mut self) -> PResult<Expr> {
        let base = self.depth;
        let mut l = self.unary()?;
        loop {
            let op = if self.eat_op("*") {
                BinOp::Mul
            } else if self.eat_op("/") {
                BinOp::Div
            } else if self.eat_op("%") {
                BinOp::Mod
            } else {
                break;
            };
            self.enter()?;
            let r = self.unary()?;
            let span = l.span.to(r.span);
            l = Expr {
                kind: ExprKind::Bin(op, Box::new(l), Box::new(r)),
                span,
            };
        }
        self.depth = base;
        Ok(l)
    }

    fn unary(&mut self) -> PResult<Expr> {
        let s = self.here();
        if self.is_op("-") || self.is_op("+") {
            let minus = self.is_op("-");
            self.p += 1;
            self.enter()?;
            let e = self.unary()?;
            self.depth -= 1;
            if !minus {
                return Ok(e);
            }
            let span = s.to(e.span);
            return Ok(Expr {
                kind: ExprKind::Neg(Box::new(e)),
                span,
            });
        }
        self.primary()
    }

    /// A type name, its range, and its arguments (`None` for `MAX` or a
    /// value that is not a whole number).
    fn type_name(&mut self) -> PResult<(String, Span, Vec<Option<u32>>)> {
        let s = self.here();
        let ty = match self.peek() {
            Some(t) if t.kind == Tk::Word || t.kind == Tk::QIdent => t.text.to_ascii_lowercase(),
            _ => return Err(self.err()),
        };
        self.p += 1;
        let mut args = Vec::new();
        if self.eat(Tk::LParen).is_some() {
            loop {
                match self.peek() {
                    Some(t) if t.kind == Tk::Number || kw(t, "MAX") => {
                        args.push(t.text.parse::<u32>().ok());
                        self.p += 1;
                    }
                    _ => return Err(self.err()),
                }
                if self.eat(Tk::Comma).is_none() {
                    break;
                }
            }
            self.expect(Tk::RParen)?;
        }
        Ok((ty, Span::new(s.start, self.prev_end()), args))
    }

    fn primary(&mut self) -> PResult<Expr> {
        let Some(t) = self.peek() else {
            return Err(self.err());
        };
        let s = t.span;
        let leaf = |kind| Expr { kind, span: s };
        match t.kind {
            Tk::Number => {
                self.p += 1;
                Ok(leaf(ExprKind::Number(t.text.clone())))
            }
            Tk::Str => {
                self.p += 1;
                Ok(leaf(ExprKind::Str(t.text.clone())))
            }
            Tk::LParen => {
                if self.peek_at(1).is_some_and(|n| kw(n, "SELECT")) {
                    return Err((UnsupportedKind::Subquery, s));
                }
                self.p += 1;
                let e = self.expr()?;
                let end = self.expect(Tk::RParen)?;
                Ok(Expr {
                    kind: ExprKind::Paren(Box::new(e)),
                    span: s.to(end),
                })
            }
            Tk::Word if kw(t, "NULL") => {
                self.p += 1;
                Ok(leaf(ExprKind::Null))
            }
            Tk::Word if kw(t, "CASE") => {
                self.p += 1;
                self.enter()?;
                let operand = if self.is_kw("WHEN") {
                    None
                } else {
                    Some(Box::new(self.expr()?))
                };
                let mut whens = Vec::new();
                while self.eat_kw("WHEN") {
                    let c = self.expr()?;
                    self.expect_kw("THEN")?;
                    let v = self.expr()?;
                    whens.push((c, v));
                }
                if whens.is_empty() {
                    return Err(self.err());
                }
                let els = if self.eat_kw("ELSE") {
                    Some(Box::new(self.expr()?))
                } else {
                    None
                };
                let end = self.expect_kw("END")?;
                self.depth -= 1;
                Ok(Expr {
                    kind: ExprKind::Case {
                        operand,
                        whens,
                        els,
                    },
                    span: s.to(end),
                })
            }
            Tk::Word if kw(t, "CAST") || kw(t, "TRY_CAST") => {
                self.p += 1;
                self.expect(Tk::LParen)?;
                let e = self.expr()?;
                self.expect_kw("AS")?;
                let (ty, ty_span, ty_args) = self.type_name()?;
                let end = self.expect(Tk::RParen)?;
                Ok(Expr {
                    kind: ExprKind::Cast {
                        e: Box::new(e),
                        ty,
                        ty_span,
                        ty_args,
                        style: None,
                    },
                    span: s.to(end),
                })
            }
            Tk::Word if kw(t, "CONVERT") || kw(t, "TRY_CONVERT") => {
                self.p += 1;
                self.expect(Tk::LParen)?;
                let (ty, ty_span, ty_args) = self.type_name()?;
                self.expect(Tk::Comma)?;
                let e = self.expr()?;
                let style = if self.eat(Tk::Comma).is_some() {
                    Some(self.additive()?.span)
                } else {
                    None
                };
                let end = self.expect(Tk::RParen)?;
                Ok(Expr {
                    kind: ExprKind::Cast {
                        e: Box::new(e),
                        ty,
                        ty_span,
                        ty_args,
                        style,
                    },
                    span: s.to(end),
                })
            }
            Tk::Word if kw(t, "CURRENT_TIMESTAMP") => {
                self.p += 1;
                Ok(leaf(ExprKind::Func {
                    name: "GETDATE".into(),
                    args: Vec::new(),
                    distinct: false,
                    star: false,
                }))
            }
            Tk::Word | Tk::QIdent
                if t.kind == Tk::QIdent
                    || !is_reserved(t)
                    || ((kw(t, "LEFT") || kw(t, "RIGHT"))
                        && self.peek_at(1).is_some_and(|n| n.kind == Tk::LParen)) =>
            {
                self.p += 1;
                if t.kind == Tk::Word && self.is(Tk::LParen) {
                    self.p += 1;
                    self.enter()?;
                    let name = t.text.to_ascii_uppercase();
                    let mut args = Vec::new();
                    let mut distinct = false;
                    let mut star = false;
                    if self.eat_op("*") {
                        star = true;
                    } else if !self.is(Tk::RParen) {
                        distinct = self.eat_kw("DISTINCT");
                        if !distinct {
                            self.eat_kw("ALL");
                        }
                        loop {
                            args.push(self.expr()?);
                            if self.eat(Tk::Comma).is_none() {
                                break;
                            }
                        }
                    }
                    let end = self.expect(Tk::RParen)?;
                    self.depth -= 1;
                    return Ok(Expr {
                        kind: ExprKind::Func {
                            name,
                            args,
                            distinct,
                            star,
                        },
                        span: s.to(end),
                    });
                }
                let mut parts = vec![t.text.clone()];
                while self.is(Tk::Dot)
                    && self
                        .peek_at(1)
                        .is_some_and(|n| n.kind == Tk::QIdent || n.kind == Tk::Word)
                {
                    self.p += 1;
                    parts.push(self.peek().map(|n| n.text.clone()).unwrap_or_default());
                    self.p += 1;
                }
                let name = parts.pop().unwrap_or_default();
                // `schema.table.col` keeps only the closest qualifier.
                let qual = parts.pop();
                Ok(Expr {
                    kind: ExprKind::Column { qual, name },
                    span: Span::new(s.start, self.prev_end()),
                })
            }
            _ => Err(self.err()),
        }
    }
}

fn n_ary(mut terms: Vec<Expr>, make: fn(Vec<Expr>) -> ExprKind) -> Expr {
    if terms.len() == 1 {
        return terms.pop().expect("one term");
    }
    let span = terms[0].span.to(terms[terms.len() - 1].span);
    Expr {
        kind: make(terms),
        span,
    }
}
