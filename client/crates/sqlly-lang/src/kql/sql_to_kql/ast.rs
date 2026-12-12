//! Syntax tree of the supported `SELECT` subset.

use super::types::{Span, UnsupportedKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone)]
pub(super) struct Expr {
    pub(super) kind: ExprKind,
    pub(super) span: Span,
}

#[derive(Debug, Clone)]
pub(super) enum ExprKind {
    Column {
        qual: Option<String>,
        name: String,
    },
    Number(String),
    Str(String),
    Null,
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    /// Flattened `a AND b AND …` (never fewer than two terms).
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Func {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
        star: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        els: Option<Box<Expr>>,
    },
    In {
        e: Box<Expr>,
        list: Vec<Expr>,
        neg: bool,
    },
    Between {
        e: Box<Expr>,
        lo: Box<Expr>,
        hi: Box<Expr>,
        neg: bool,
    },
    Like {
        e: Box<Expr>,
        pat: Box<Expr>,
        neg: bool,
    },
    IsNull {
        e: Box<Expr>,
        neg: bool,
    },
    Cast {
        e: Box<Expr>,
        ty: String,
        ty_span: Span,
        /// `varchar(20)` → `[Some(20)]`; `MAX` is `None`.
        ty_args: Vec<Option<u32>>,
        style: Option<Span>,
    },
    Paren(Box<Expr>),
}

#[derive(Debug, Clone)]
pub(super) enum Item {
    Star(Option<String>, Span),
    Expr { e: Expr, alias: Option<String> },
}

#[derive(Debug, Clone)]
pub(super) struct TableRef {
    pub(super) name: String,
    pub(super) qualifier_dropped: bool,
    /// A three- or four-part name: the database (or server) was dropped.
    pub(super) database_dropped: bool,
    pub(super) alias: Option<String>,
    pub(super) span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Debug, Clone)]
pub(super) struct Join {
    pub(super) kind: JoinKind,
    pub(super) table: TableRef,
    pub(super) on: Expr,
    pub(super) span: Span,
}

#[derive(Debug, Clone)]
pub(super) struct Query {
    pub(super) distinct: bool,
    pub(super) top: Option<(u64, Span)>,
    pub(super) items: Vec<Item>,
    pub(super) select_span: Span,
    pub(super) from: TableRef,
    pub(super) joins: Vec<Join>,
    pub(super) where_: Option<(Expr, Span)>,
    pub(super) group_by: Option<(Vec<Expr>, Span)>,
    pub(super) having: Option<(Expr, Span)>,
    pub(super) order_by: Option<(Vec<OrderTerm>, Span)>,
    pub(super) limit: Option<(u64, Span)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SortDir {
    Asc,
    Desc,
}

/// An `ORDER BY` expression and its direction (`None` when not written).
#[derive(Debug, Clone)]
pub(super) struct OrderTerm {
    pub(super) e: Expr,
    pub(super) dir: Option<SortDir>,
}

pub(super) type PErr = (UnsupportedKind, Span);
pub(super) type PResult<T> = Result<T, PErr>;

pub(super) const MAX_DEPTH: usize = 32;
