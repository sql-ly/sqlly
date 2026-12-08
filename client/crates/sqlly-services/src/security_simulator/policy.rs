use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlly_core::DatabaseType;

use super::core::SimText;
use super::core::{
    DataOutcome, Decision, ExecutionSecurityMode, NativeAction, NativeId, Outcome, PolicyModality,
    SecuritySnapshot, SessionContext,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredicateValue {
    Null,
    Bool(bool),
    Int(i64),
    Text(String),
}

impl PredicateValue {
    fn equals_sql(&self, other: &Self) -> Option<bool> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => None,
            (Self::Bool(a), Self::Bool(b)) => Some(a == b),
            (Self::Int(a), Self::Int(b)) => Some(a == b),
            (Self::Int(a), Self::Text(b)) | (Self::Text(b), Self::Int(a)) => {
                b.trim().parse::<i64>().ok().map(|parsed| *a == parsed)
            }
            (Self::Text(a), Self::Text(b)) => Some(a == b),
            _ => Some(false),
        }
    }

    fn compare_ord(&self, other: &Self) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => None,
            (Self::Int(a), Self::Int(b)) => Some(a.cmp(b)),
            (Self::Text(a), Self::Text(b)) => Some(a.cmp(b)),
            (Self::Int(a), Self::Text(b)) => b.trim().parse::<i64>().ok().map(|p| a.cmp(&p)),
            (Self::Text(a), Self::Int(b)) => a.trim().parse::<i64>().ok().map(|p| p.cmp(b)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredicateEval {
    True,
    False,
    Null,
    Unknown { reason: String },
}

impl PredicateEval {
    pub fn is_truthy(&self) -> Option<bool> {
        match self {
            Self::True => Some(true),
            Self::False | Self::Null => Some(false),
            Self::Unknown { .. } => None,
        }
    }

    fn and(self, rhs: Self) -> Self {
        match (&self, &rhs) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            (Self::Unknown { reason }, _) | (_, Self::Unknown { reason }) => Self::Unknown {
                reason: reason.clone(),
            },
            _ => Self::Null,
        }
    }

    fn or(self, rhs: Self) -> Self {
        match (&self, &rhs) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            (Self::Unknown { reason }, _) | (_, Self::Unknown { reason }) => Self::Unknown {
                reason: reason.clone(),
            },
            _ => Self::Null,
        }
    }

    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Null => Self::Null,
            Self::Unknown { reason } => Self::Unknown { reason },
        }
    }
}

pub struct EvalEnvironment<'a> {
    pub principal: &'a str,
    pub login: Option<&'a str>,
    pub active_roles: &'a [NativeId],
    pub session: &'a SessionContext,
    pub row: &'a BTreeMap<String, PredicateValue>,
}

/// Evaluates a policy expression safely as pure data without executing SQL or user functions.
pub fn evaluate_predicate_static(expr: &str, env: &EvalEnvironment<'_>) -> PredicateEval {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return PredicateEval::True;
    }
    let tokens = match tokenize(trimmed) {
        Ok(t) => t,
        Err(reason) => return PredicateEval::Unknown { reason },
    };
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
    };
    let ast = match parser.parse_or() {
        Ok(node) => node,
        Err(reason) => return PredicateEval::Unknown { reason },
    };
    if parser.pos < parser.tokens.len() {
        return PredicateEval::Unknown {
            reason: format!(
                "Unsupported trailing syntax near '{}'",
                parser.tokens[parser.pos].raw()
            ),
        };
    }
    eval_expr(&ast, env)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Str(String),
    Int(i64),
    LParen,
    RParen,
    Comma,
    Dot,
    Eq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
    CastSep,
}

impl Tok {
    fn raw(&self) -> String {
        match self {
            Self::Ident(s) => s.clone(),
            Self::Str(s) => format!("'{s}'"),
            Self::Int(n) => n.to_string(),
            Self::LParen => "(".to_string(),
            Self::RParen => ")".to_string(),
            Self::Comma => ",".to_string(),
            Self::Dot => ".".to_string(),
            Self::Eq => "=".to_string(),
            Self::Neq => "<>".to_string(),
            Self::Lt => "<".to_string(),
            Self::Le => "<=".to_string(),
            Self::Gt => ">".to_string(),
            Self::Ge => ">=".to_string(),
            Self::CastSep => "::".to_string(),
        }
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self, Self::Ident(s) if s.eq_ignore_ascii_case(kw))
    }
}

fn tokenize(input: &str) -> Result<Vec<Tok>, String> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if (b == b'N' || b == b'n') && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            i += 1;
            continue;
        }
        match b {
            b'(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            b',' => {
                out.push(Tok::Comma);
                i += 1;
            }
            b'.' => {
                out.push(Tok::Dot);
                i += 1;
            }
            b'=' => {
                out.push(Tok::Eq);
                i += 1;
            }
            b'!' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                out.push(Tok::Neq);
                i += 2;
            }
            b'<' if i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                out.push(Tok::Neq);
                i += 2;
            }
            b'<' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                out.push(Tok::Le);
                i += 2;
            }
            b'<' => {
                out.push(Tok::Lt);
                i += 1;
            }
            b'>' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                out.push(Tok::Ge);
                i += 2;
            }
            b'>' => {
                out.push(Tok::Gt);
                i += 1;
            }
            b':' if i + 1 < bytes.len() && bytes[i + 1] == b':' => {
                out.push(Tok::CastSep);
                i += 2;
            }
            b'\'' => {
                i += 1;
                let mut val = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            val.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = input[i..].chars().next().unwrap();
                        val.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err("Unterminated string literal in policy predicate".to_string());
                }
                out.push(Tok::Str(val));
            }
            b'"' | b'[' | b'`' => {
                let close = match b {
                    b'[' => b']',
                    other => other,
                };
                i += 1;
                let mut ident = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == close {
                        if i + 1 < bytes.len() && bytes[i + 1] == close {
                            ident.push(close as char);
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = input[i..].chars().next().unwrap();
                        ident.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err("Unterminated quoted identifier in policy predicate".to_string());
                }
                out.push(Tok::Ident(ident));
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let parsed = input[start..i]
                    .parse::<i64>()
                    .map_err(|_| "Invalid integer literal in policy predicate".to_string())?;
                out.push(Tok::Int(parsed));
            }
            c if c.is_ascii_digit() => {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let parsed = input[start..i]
                    .parse::<i64>()
                    .map_err(|_| "Invalid integer literal in policy predicate".to_string())?;
                out.push(Tok::Int(parsed));
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c == b'@' => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
                {
                    i += 1;
                }
                out.push(Tok::Ident(input[start..i].to_string()));
            }
            _ => {
                return Err(format!(
                    "Unsupported operator or token in policy expression near '{}'",
                    &input[i..]
                ));
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
enum Expr {
    Or(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        items: Vec<ValueExpr>,
        negated: bool,
    },
    Cmp {
        left: ValueExpr,
        op: CmpOp,
        right: ValueExpr,
    },
    BoolValue(ValueExpr),
}

#[derive(Debug, Clone, Copy)]
enum CmpOp {
    Eq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone)]
enum ValueExpr {
    Literal(PredicateValue),
    Column(Vec<String>),
    Func {
        name: String,
        args: Vec<ValueExpr>,
    },
    Cast {
        inner: Box<ValueExpr>,
        target_type: String,
    },
}

struct Parser<'a> {
    tokens: &'a [Tok],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut node = self.parse_and()?;
        while self.peek().is_some_and(|t| t.is_kw("OR")) {
            self.pos += 1;
            let rhs = self.parse_and()?;
            node = Expr::Or(Box::new(node), Box::new(rhs));
        }
        Ok(node)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut node = self.parse_not()?;
        while self.peek().is_some_and(|t| t.is_kw("AND")) {
            self.pos += 1;
            let rhs = self.parse_not()?;
            node = Expr::And(Box::new(node), Box::new(rhs));
        }
        Ok(node)
    }

    fn parse_not(&mut self) -> Result<Expr, String> {
        if self.peek().is_some_and(|t| t.is_kw("NOT")) {
            self.pos += 1;
            return Ok(Expr::Not(Box::new(self.parse_not()?)));
        }
        self.parse_predicate()
    }

    fn parse_predicate(&mut self) -> Result<Expr, String> {
        if matches!(self.peek(), Some(Tok::LParen)) {
            let saved = self.pos;
            self.pos += 1;
            if self.peek().is_some_and(|t| t.is_kw("SELECT")) {
                return Err(
                    "Subqueries in policy predicates cannot be evaluated statically".to_string(),
                );
            }
            if let Ok(inner) = self.parse_or()
                && matches!(self.peek(), Some(Tok::RParen))
            {
                self.pos += 1;
                if !matches!(
                    self.peek(),
                    Some(Tok::Eq | Tok::Neq | Tok::Lt | Tok::Le | Tok::Gt | Tok::Ge | Tok::CastSep)
                ) && !self
                    .peek()
                    .is_some_and(|t| t.is_kw("IS") || t.is_kw("IN") || t.is_kw("NOT"))
                {
                    return Ok(inner);
                }
            }
            self.pos = saved;
        }

        let left = self.parse_value()?;

        if self.peek().is_some_and(|t| t.is_kw("IS")) {
            self.pos += 1;
            let negated = if self.peek().is_some_and(|t| t.is_kw("NOT")) {
                self.pos += 1;
                true
            } else {
                false
            };
            if self.peek().is_some_and(|t| t.is_kw("NULL")) {
                self.pos += 1;
                return Ok(Expr::IsNull {
                    expr: Box::new(Expr::BoolValue(left)),
                    negated,
                });
            }
            if self.peek().is_some_and(|t| t.is_kw("TRUE")) {
                self.pos += 1;
                let cmp = Expr::Cmp {
                    left,
                    op: CmpOp::Eq,
                    right: ValueExpr::Literal(PredicateValue::Bool(true)),
                };
                return Ok(if negated {
                    Expr::Not(Box::new(cmp))
                } else {
                    cmp
                });
            }
            return Err("Unsupported IS clause in policy predicate".to_string());
        }

        let negated_in = if self.peek().is_some_and(|t| t.is_kw("NOT")) {
            self.pos += 1;
            true
        } else {
            false
        };
        if self.peek().is_some_and(|t| t.is_kw("IN")) {
            self.pos += 1;
            if !matches!(self.peek(), Some(Tok::LParen)) {
                return Err("Expected '(' after IN".to_string());
            }
            self.pos += 1;
            if self.peek().is_some_and(|t| t.is_kw("SELECT")) {
                return Err(
                    "Subqueries in IN (...) policy predicates cannot be evaluated statically"
                        .to_string(),
                );
            }
            let mut items = Vec::new();
            loop {
                items.push(self.parse_value()?);
                if matches!(self.peek(), Some(Tok::Comma)) {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if !matches!(self.peek(), Some(Tok::RParen)) {
                return Err("Expected ')' closing IN list".to_string());
            }
            self.pos += 1;
            return Ok(Expr::InList {
                expr: Box::new(Expr::BoolValue(left)),
                items,
                negated: negated_in,
            });
        } else if negated_in {
            return Err("Unexpected NOT in policy predicate".to_string());
        }

        let op = match self.peek() {
            Some(Tok::Eq) => Some(CmpOp::Eq),
            Some(Tok::Neq) => Some(CmpOp::Neq),
            Some(Tok::Lt) => Some(CmpOp::Lt),
            Some(Tok::Le) => Some(CmpOp::Le),
            Some(Tok::Gt) => Some(CmpOp::Gt),
            Some(Tok::Ge) => Some(CmpOp::Ge),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            let right = self.parse_value()?;
            return Ok(Expr::Cmp { left, op, right });
        }

        Ok(Expr::BoolValue(left))
    }

    fn parse_value(&mut self) -> Result<ValueExpr, String> {
        let mut val = if matches!(self.peek(), Some(Tok::LParen)) {
            self.pos += 1;
            if self.peek().is_some_and(|t| t.is_kw("SELECT")) {
                return Err(
                    "Scalar subqueries in policy predicates cannot be evaluated statically"
                        .to_string(),
                );
            }
            let inner = self.parse_value()?;
            if !matches!(self.peek(), Some(Tok::RParen)) {
                return Err("Expected ')' around parenthesized value".to_string());
            }
            self.pos += 1;
            inner
        } else {
            match self.peek().cloned() {
                Some(Tok::Str(s)) => {
                    self.pos += 1;
                    ValueExpr::Literal(PredicateValue::Text(s))
                }
                Some(Tok::Int(n)) => {
                    self.pos += 1;
                    ValueExpr::Literal(PredicateValue::Int(n))
                }
                Some(Tok::Ident(s)) if s.eq_ignore_ascii_case("NULL") => {
                    self.pos += 1;
                    ValueExpr::Literal(PredicateValue::Null)
                }
                Some(Tok::Ident(s)) if s.eq_ignore_ascii_case("TRUE") => {
                    self.pos += 1;
                    ValueExpr::Literal(PredicateValue::Bool(true))
                }
                Some(Tok::Ident(s)) if s.eq_ignore_ascii_case("FALSE") => {
                    self.pos += 1;
                    ValueExpr::Literal(PredicateValue::Bool(false))
                }
                Some(Tok::Ident(s)) if s.eq_ignore_ascii_case("CAST") => {
                    self.pos += 1;
                    if !matches!(self.peek(), Some(Tok::LParen)) {
                        return Err("Expected '(' after CAST".to_string());
                    }
                    self.pos += 1;
                    let inner = self.parse_value()?;
                    if !self.peek().is_some_and(|t| t.is_kw("AS")) {
                        return Err("Expected AS in CAST expression".to_string());
                    }
                    self.pos += 1;
                    let mut ty = Vec::new();
                    while let Some(tok) = self.peek() {
                        if matches!(tok, Tok::RParen) {
                            break;
                        }
                        ty.push(tok.raw());
                        self.pos += 1;
                    }
                    if !matches!(self.peek(), Some(Tok::RParen)) {
                        return Err("Expected ')' closing CAST".to_string());
                    }
                    self.pos += 1;
                    ValueExpr::Cast {
                        inner: Box::new(inner),
                        target_type: ty.join(""),
                    }
                }
                Some(Tok::Ident(first)) => {
                    self.pos += 1;
                    let mut parts = vec![first];
                    while matches!(self.peek(), Some(Tok::Dot)) {
                        self.pos += 1;
                        match self.peek().cloned() {
                            Some(Tok::Ident(seg)) => {
                                self.pos += 1;
                                parts.push(seg);
                            }
                            _ => return Err("Expected identifier after '.'".to_string()),
                        }
                    }
                    if matches!(self.peek(), Some(Tok::LParen)) {
                        self.pos += 1;
                        let mut args = Vec::new();
                        if !matches!(self.peek(), Some(Tok::RParen)) {
                            loop {
                                args.push(self.parse_value()?);
                                if matches!(self.peek(), Some(Tok::Comma)) {
                                    self.pos += 1;
                                } else {
                                    break;
                                }
                            }
                        }
                        if !matches!(self.peek(), Some(Tok::RParen)) {
                            return Err("Expected ')' closing function call".to_string());
                        }
                        self.pos += 1;
                        ValueExpr::Func {
                            name: parts.join("."),
                            args,
                        }
                    } else {
                        ValueExpr::Column(parts)
                    }
                }
                other => {
                    return Err(format!(
                        "Unexpected token {:?} in policy value expression",
                        other.map(|t| t.raw())
                    ));
                }
            }
        };

        while matches!(self.peek(), Some(Tok::CastSep)) {
            self.pos += 1;
            match self.peek().cloned() {
                Some(Tok::Ident(ty)) => {
                    self.pos += 1;
                    val = ValueExpr::Cast {
                        inner: Box::new(val),
                        target_type: ty,
                    };
                }
                _ => return Err("Expected type name after '::'".to_string()),
            }
        }
        Ok(val)
    }
}

fn eval_expr(expr: &Expr, env: &EvalEnvironment<'_>) -> PredicateEval {
    match expr {
        Expr::Or(a, b) => eval_expr(a, env).or(eval_expr(b, env)),
        Expr::And(a, b) => eval_expr(a, env).and(eval_expr(b, env)),
        Expr::Not(inner) => eval_expr(inner, env).not(),
        Expr::IsNull { expr, negated } => match expr.as_ref() {
            Expr::BoolValue(v) => match eval_value(v, env) {
                Ok(PredicateValue::Null) => {
                    if *negated {
                        PredicateEval::False
                    } else {
                        PredicateEval::True
                    }
                }
                Ok(_) => {
                    if *negated {
                        PredicateEval::True
                    } else {
                        PredicateEval::False
                    }
                }
                Err(reason) => PredicateEval::Unknown { reason },
            },
            other => eval_expr(other, env),
        },
        Expr::InList {
            expr,
            items,
            negated,
        } => {
            let lhs = match expr.as_ref() {
                Expr::BoolValue(v) => match eval_value(v, env) {
                    Ok(val) => val,
                    Err(reason) => return PredicateEval::Unknown { reason },
                },
                _ => {
                    return PredicateEval::Unknown {
                        reason: "Unsupported left-hand expression in IN list".to_string(),
                    };
                }
            };
            if lhs == PredicateValue::Null {
                return PredicateEval::Null;
            }
            let mut saw_null = false;
            for item in items {
                let rhs = match eval_value(item, env) {
                    Ok(v) => v,
                    Err(reason) => return PredicateEval::Unknown { reason },
                };
                match lhs.equals_sql(&rhs) {
                    Some(true) => {
                        return if *negated {
                            PredicateEval::False
                        } else {
                            PredicateEval::True
                        };
                    }
                    Some(false) => {}
                    None => saw_null = true,
                }
            }
            if saw_null {
                PredicateEval::Null
            } else if *negated {
                PredicateEval::True
            } else {
                PredicateEval::False
            }
        }
        Expr::Cmp { left, op, right } => {
            let lval = match eval_value(left, env) {
                Ok(v) => v,
                Err(reason) => return PredicateEval::Unknown { reason },
            };
            let rval = match eval_value(right, env) {
                Ok(v) => v,
                Err(reason) => return PredicateEval::Unknown { reason },
            };
            if lval == PredicateValue::Null || rval == PredicateValue::Null {
                return PredicateEval::Null;
            }
            let res = match op {
                CmpOp::Eq => lval.equals_sql(&rval),
                CmpOp::Neq => lval.equals_sql(&rval).map(|b| !b),
                CmpOp::Lt => lval.compare_ord(&rval).map(|o| o.is_lt()),
                CmpOp::Le => lval.compare_ord(&rval).map(|o| o.is_le()),
                CmpOp::Gt => lval.compare_ord(&rval).map(|o| o.is_gt()),
                CmpOp::Ge => lval.compare_ord(&rval).map(|o| o.is_ge()),
            };
            match res {
                Some(true) => PredicateEval::True,
                Some(false) => PredicateEval::False,
                None => PredicateEval::Unknown {
                    reason: "Incompatible scalar types in policy comparison".to_string(),
                },
            }
        }
        Expr::BoolValue(v) => match eval_value(v, env) {
            Ok(PredicateValue::Bool(true)) => PredicateEval::True,
            Ok(PredicateValue::Bool(false)) => PredicateEval::False,
            Ok(PredicateValue::Null) => PredicateEval::Null,
            Ok(PredicateValue::Int(1)) => PredicateEval::True,
            Ok(PredicateValue::Int(0)) => PredicateEval::False,
            Ok(other) => PredicateEval::Unknown {
                reason: format!("Scalar value {other:?} cannot be evaluated as boolean"),
            },
            Err(reason) => PredicateEval::Unknown { reason },
        },
    }
}

fn lookup_session_attr(session: &SessionContext, key: &str) -> Option<String> {
    if let Some(v) = session.attributes.get(key) {
        return Some(v.clone());
    }
    for (k, v) in &session.attributes {
        if k.eq_ignore_ascii_case(key) {
            return Some(v.clone());
        }
    }
    for (k, v) in &session.pooled_dirty_attributes {
        if k.eq_ignore_ascii_case(key) {
            return Some(v.clone());
        }
    }
    if key.to_ascii_lowercase().contains("tenant")
        && let Some(t) = &session.tenant_id
    {
        return Some(t.clone());
    }
    None
}

fn eval_value(expr: &ValueExpr, env: &EvalEnvironment<'_>) -> Result<PredicateValue, String> {
    match expr {
        ValueExpr::Literal(v) => Ok(v.clone()),
        ValueExpr::Cast { inner, target_type } => {
            let v = eval_value(inner, env)?;
            if v == PredicateValue::Null {
                return Ok(PredicateValue::Null);
            }
            let ty = target_type.to_ascii_lowercase();
            if ty.contains("int") || ty.contains("numeric") {
                if let PredicateValue::Text(s) = &v {
                    if s.trim().is_empty() {
                        return Err("Empty string cast to integer fails at runtime".to_string());
                    }
                    return s
                        .trim()
                        .parse::<i64>()
                        .map(PredicateValue::Int)
                        .map_err(|_| format!("Cannot cast '{s}' to {target_type}"));
                }
            } else if ty.contains("text") || ty.contains("char") || ty.contains("uuid") {
                return Ok(match v {
                    PredicateValue::Int(n) => PredicateValue::Text(n.to_string()),
                    PredicateValue::Bool(b) => PredicateValue::Text(b.to_string()),
                    other => other,
                });
            }
            Ok(v)
        }
        ValueExpr::Column(parts) => {
            if parts.len() == 1 {
                let ident = &parts[0];
                if ident.eq_ignore_ascii_case("current_user") || ident.eq_ignore_ascii_case("user")
                {
                    return Ok(PredicateValue::Text(env.principal.to_string()));
                }
                if ident.eq_ignore_ascii_case("session_user") {
                    return Ok(PredicateValue::Text(
                        env.login.unwrap_or(env.principal).to_string(),
                    ));
                }
            }
            let Some(col_name) = parts.last() else {
                return Err("empty column reference".to_string());
            };
            if let Some(val) = env.row.get(col_name) {
                return Ok(val.clone());
            }
            for (k, val) in env.row {
                if k.eq_ignore_ascii_case(col_name) {
                    return Ok(val.clone());
                }
            }
            let joined = parts.join(".");
            Err(format!(
                "Unresolved column or session identifier '{joined}' in synthetic row"
            ))
        }
        ValueExpr::Func { name, args } => {
            let norm = name
                .rsplit('.')
                .next()
                .unwrap_or(name.as_str())
                .to_ascii_lowercase();
            match norm.as_str() {
                "current_setting" => {
                    let Some(first) = args.first() else {
                        return Err("current_setting requires a setting name".to_string());
                    };
                    let PredicateValue::Text(key) = eval_value(first, env)? else {
                        return Err("current_setting requires a text key".to_string());
                    };
                    let missing_ok = match args.get(1) {
                        Some(arg) => matches!(eval_value(arg, env)?, PredicateValue::Bool(true)),
                        None => false,
                    };
                    match lookup_session_attr(env.session, &key) {
                        Some(val) => Ok(PredicateValue::Text(val)),
                        None if missing_ok => Ok(PredicateValue::Null),
                        None => Err(format!(
                            "PostgreSQL current_setting('{key}') is unset and missing_ok is false"
                        )),
                    }
                }
                "session_context" => {
                    let Some(first) = args.first() else {
                        return Err("SESSION_CONTEXT requires a key".to_string());
                    };
                    let PredicateValue::Text(key) = eval_value(first, env)? else {
                        return Err("SESSION_CONTEXT requires a string key".to_string());
                    };
                    Ok(match lookup_session_attr(env.session, &key) {
                        Some(val) => PredicateValue::Text(val),
                        None => PredicateValue::Null,
                    })
                }
                "sys_context" => {
                    if args.len() < 2 {
                        return Err("SYS_CONTEXT requires namespace and parameter".to_string());
                    }
                    let PredicateValue::Text(ns) = eval_value(&args[0], env)? else {
                        return Err("SYS_CONTEXT namespace must be text".to_string());
                    };
                    let PredicateValue::Text(param) = eval_value(&args[1], env)? else {
                        return Err("SYS_CONTEXT parameter must be text".to_string());
                    };
                    if ns.eq_ignore_ascii_case("USERENV")
                        && param.eq_ignore_ascii_case("SESSION_USER")
                    {
                        return Ok(PredicateValue::Text(env.principal.to_string()));
                    }
                    let combined = format!("{ns}.{param}");
                    match lookup_session_attr(env.session, &combined)
                        .or_else(|| lookup_session_attr(env.session, &param))
                    {
                        Some(val) => Ok(PredicateValue::Text(val)),
                        None => Err(format!(
                            "Oracle application context {ns}.{param} is unavailable in static session"
                        )),
                    }
                }
                "user_name" | "current_user" | "currentuser" => {
                    Ok(PredicateValue::Text(env.principal.to_string()))
                }
                "suser_sname" | "original_login" | "session_user" => Ok(PredicateValue::Text(
                    env.login.unwrap_or(env.principal).to_string(),
                )),
                "nullif" if args.len() == 2 => {
                    let a = eval_value(&args[0], env)?;
                    let b = eval_value(&args[1], env)?;
                    if a.equals_sql(&b) == Some(true) {
                        Ok(PredicateValue::Null)
                    } else {
                        Ok(a)
                    }
                }
                "coalesce" | "isnull" if !args.is_empty() => {
                    for arg in args {
                        let v = eval_value(arg, env)?;
                        if v != PredicateValue::Null {
                            return Ok(v);
                        }
                    }
                    Ok(PredicateValue::Null)
                }
                "lower" if args.len() == 1 => match eval_value(&args[0], env)? {
                    PredicateValue::Text(s) => Ok(PredicateValue::Text(s.to_lowercase())),
                    PredicateValue::Null => Ok(PredicateValue::Null),
                    _ => Err("LOWER expects text".to_string()),
                },
                "upper" if args.len() == 1 => match eval_value(&args[0], env)? {
                    PredicateValue::Text(s) => Ok(PredicateValue::Text(s.to_uppercase())),
                    PredicateValue::Null => Ok(PredicateValue::Null),
                    _ => Err("UPPER expects text".to_string()),
                },
                "is_member" | "is_rolemember" if args.len() == 1 => {
                    let PredicateValue::Text(role) = eval_value(&args[0], env)? else {
                        return Err("IS_MEMBER expects role name string".to_string());
                    };
                    let matched = env
                        .active_roles
                        .iter()
                        .any(|r| r.as_str().eq_ignore_ascii_case(&role));
                    Ok(PredicateValue::Int(i64::from(matched)))
                }
                "pg_has_role" if args.len() >= 2 => {
                    let role_arg = if args.len() == 2 { &args[0] } else { &args[1] };
                    let PredicateValue::Text(role) = eval_value(role_arg, env)? else {
                        return Err("pg_has_role expects role name text".to_string());
                    };
                    let matched = env
                        .active_roles
                        .iter()
                        .any(|r| r.as_str().eq_ignore_ascii_case(&role));
                    Ok(PredicateValue::Bool(matched))
                }
                _ => Err(format!(
                    "Unsupported or arbitrary function '{name}' is not executed during static policy evaluation"
                )),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLabScenario {
    pub id: String,
    pub name: String,
    pub description: String,
    pub principal: NativeId,
    pub resource: NativeId,
    pub action: NativeAction,
    pub session: SessionContext,
    pub synthetic_existing_row: BTreeMap<String, PredicateValue>,
    pub synthetic_proposed_row: Option<BTreeMap<String, PredicateValue>>,
    pub expected_visibility: Option<PredicateEval>,
    pub expected_write_acceptance: Option<PredicateEval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLabResult {
    pub scenario_id: String,
    pub scenario_name: String,
    pub authorization: Outcome,
    pub rls_applicable: bool,
    pub rls_bypassed_reason: Option<SimText>,
    pub row_visibility: PredicateEval,
    pub write_acceptance: Option<PredicateEval>,
    pub effective_row_outcome: DataOutcome,
    pub masked_columns: Vec<String>,
    pub cross_tenant_bypass_warnings: Vec<SimText>,
    pub matched_expectations: bool,
    pub policy_traces: Vec<SimText>,
}

/// Evaluates a Policy Lab scenario against a snapshot and its base authorization decision.
pub fn run_policy_lab_scenario(
    snapshot: &SecuritySnapshot,
    base_decision: &Decision,
    scenario: &PolicyLabScenario,
) -> PolicyLabResult {
    let closure = snapshot.membership_closure(&scenario.principal, &scenario.session);
    let login = snapshot
        .principal(&scenario.principal)
        .and_then(|p| p.attributes.mapped_login.as_ref())
        .map(NativeId::as_str);

    let mut cross_tenant_bypass_warnings = Vec::new();
    let mut masked_columns = base_decision.applied_masks.clone();

    let Some(res) = snapshot.resource(&scenario.resource) else {
        return PolicyLabResult {
            scenario_id: scenario.id.clone(),
            scenario_name: scenario.name.clone(),
            authorization: Outcome::Unknown,
            rls_applicable: false,
            rls_bypassed_reason: None,
            row_visibility: PredicateEval::Unknown {
                reason: "Target resource not found in snapshot".to_string(),
            },
            write_acceptance: None,
            effective_row_outcome: DataOutcome::Unknown,
            masked_columns,
            cross_tenant_bypass_warnings,
            matched_expectations: false,
            policy_traces: Vec::new(),
        };
    };

    // Detect definer view or cross-tenant indirect bypasses on dependent base tables.
    if matches!(
        res.attributes.security_mode,
        Some(ExecutionSecurityMode::Definer { .. } | ExecutionSecurityMode::OwnerChained)
    ) {
        for dep_id in &res.attributes.dependencies {
            if let Some(dep) = snapshot.resource(dep_id)
                && (dep.attributes.is_tenant_scoped || dep.attributes.rls_enabled)
            {
                if dep.attributes.rls_enabled && !dep.attributes.force_rls {
                    cross_tenant_bypass_warnings.push(sim_text!(
                        "services.security_simulator.policy_lab.tenant_warning.view_routine_executes_under_owner_definer",
                        "View or routine '{res_name}' executes under owner/definer context over tenant table '{dep_name}' where FORCE RLS is off; owner bypass may expose cross-tenant rows.",
                        res_name = res.display_name,
                        dep_name = dep.display_name
                    ));
                } else if !dep.attributes.rls_enabled {
                    cross_tenant_bypass_warnings.push(sim_text!(
                        "services.security_simulator.policy_lab.tenant_warning.definer_object_references_tenant_scoped_table",
                        "Definer object '{res_name}' references tenant-scoped table '{dep_name}' without row-level security.",
                        res_name = res.display_name,
                        dep_name = dep.display_name
                    ));
                }
            }
        }
    }

    if !scenario.session.pooled_dirty_attributes.is_empty() {
        let keys = scenario
            .session
            .pooled_dirty_attributes
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        cross_tenant_bypass_warnings.push(sim_text!(
            "services.security_simulator.policy_lab.tenant_warning.pooled_session_carries_unreset_context_keys",
            "Pooled session carries unreset context keys ({keys}); tenant predicates reading session attributes may leak the prior caller's tenant.",
            keys = keys
        ));
    }

    if base_decision.authorization == Outcome::Denied {
        let matched = scenario
            .expected_visibility
            .as_ref()
            .is_none_or(|exp| exp == &PredicateEval::False);
        return PolicyLabResult {
            scenario_id: scenario.id.clone(),
            scenario_name: scenario.name.clone(),
            authorization: Outcome::Denied,
            rls_applicable: false,
            rls_bypassed_reason: None,
            row_visibility: PredicateEval::False,
            write_acceptance: scenario
                .synthetic_proposed_row
                .as_ref()
                .map(|_| PredicateEval::False),
            effective_row_outcome: DataOutcome::NoRows,
            masked_columns,
            cross_tenant_bypass_warnings,
            matched_expectations: matched,
            policy_traces: vec![sim_text!(
                "services.security_simulator.policy_lab.trace.statement_authorization_denied_before_row_policy",
                "Statement authorization denied before row policy evaluation."
            )],
        };
    }

    // Bypass attributes belong to the role the session runs as (the SET ROLE
    // target, else the principal itself); like PostgreSQL's SUPERUSER and
    // BYPASSRLS they are never inherited through role membership.
    let current_role = scenario
        .session
        .activated_roles
        .as_ref()
        .and_then(|roles| roles.last())
        .filter(|r| closure.active_roles.contains(*r))
        .unwrap_or(&scenario.principal);
    let current_meta = snapshot.principal(current_role);
    // SQL Server applies security predicates to every user: sysadmin, dbo and
    // the table owner are filtered too unless the predicate lets them through.
    let engine_has_rls_bypass = !matches!(
        snapshot.database_type,
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
    );
    let is_superuser =
        engine_has_rls_bypass && current_meta.is_some_and(|p| p.attributes.is_superuser);
    let has_bypass_rls =
        engine_has_rls_bypass && current_meta.is_some_and(|p| p.attributes.bypass_rls);
    let is_owner = engine_has_rls_bypass
        && res
            .attributes
            .owner
            .as_ref()
            .is_some_and(|owner| closure.active_roles.contains(owner));

    let applicable_policies: Vec<_> = snapshot
        .policies
        .iter()
        .filter(|p| {
            p.enabled
                && p.resource == scenario.resource
                && p.command.applies_to(&scenario.action)
                && (p.target_roles.is_empty()
                    || p.target_roles.iter().any(|tr| {
                        tr.as_str().eq_ignore_ascii_case("PUBLIC")
                            || closure.active_roles.contains(tr)
                    }))
        })
        .collect();

    let rls_active_on_object = res.attributes.rls_enabled || !applicable_policies.is_empty();
    let bypass_reason = if !rls_active_on_object {
        None
    } else if is_superuser {
        Some(sim_text!(
            "services.security_simulator.policy_lab.trace.superuser_bypasses_row_policies",
            "Principal has superuser/sysadmin authority bypassing row policies."
        ))
    } else if has_bypass_rls {
        Some(sim_text!(
            "services.security_simulator.policy_lab.trace.bypassrls_bypasses_row_policies",
            "Principal holds BYPASSRLS bypassing row policies."
        ))
    } else if is_owner && !res.attributes.force_rls && res.attributes.rls_enabled {
        Some(sim_text!(
            "services.security_simulator.policy_lab.trace.owner_bypasses_rls_without_force",
            "Object owner bypasses RLS because FORCE ROW LEVEL SECURITY is disabled."
        ))
    } else {
        None
    };

    let mut traces: Vec<SimText> = Vec::new();
    let (row_visibility, write_acceptance, effective_row_outcome) = if !rls_active_on_object {
        if res.attributes.is_tenant_scoped {
            traces.push(
                sim_text!(
                    "services.security_simulator.policy_lab.trace.table_tenant_column_but_no_database",
                    "Table has a tenant column, but no database row policy is enabled; column presence alone does not isolate tenants."
                ),
            );
        }
        (
            PredicateEval::True,
            scenario
                .synthetic_proposed_row
                .as_ref()
                .map(|_| PredicateEval::True),
            DataOutcome::FullRows,
        )
    } else if let Some(reason) = &bypass_reason {
        traces.push(reason.clone());
        (
            PredicateEval::True,
            scenario
                .synthetic_proposed_row
                .as_ref()
                .map(|_| PredicateEval::True),
            DataOutcome::FullRows,
        )
    } else if applicable_policies.is_empty() {
        traces.push(sim_text!(
            "services.security_simulator.policy_lab.trace.rls_enabled_no_applicable_policy_active",
            "RLS is enabled with no applicable policy for active roles: default row denial applies."
        ));
        (
            PredicateEval::False,
            scenario
                .synthetic_proposed_row
                .as_ref()
                .map(|_| PredicateEval::False),
            DataOutcome::NoRows,
        )
    } else {
        let read_env = EvalEnvironment {
            principal: scenario.principal.as_str(),
            login,
            active_roles: &closure.active_roles,
            session: &scenario.session,
            row: &scenario.synthetic_existing_row,
        };

        let mut permissive_using: Vec<PredicateEval> = Vec::new();
        let mut restrictive_using: Vec<PredicateEval> = Vec::new();
        for pol in &applicable_policies {
            if let Some(using_expr) = &pol.using_predicate {
                let outcome = evaluate_predicate_static(using_expr, &read_env);
                traces.push(sim_text!(
                    "services.security_simulator.policy_lab.trace.policy_using",
                    "Policy '{pol_name}' ({modality} USING): {using_expr} -> {outcome}",
                    pol_name = pol.name,
                    modality = format!("{:?}", pol.modality),
                    using_expr = using_expr,
                    outcome = format!("{:?}", outcome)
                ));
                match pol.modality {
                    PolicyModality::Permissive => permissive_using.push(outcome),
                    PolicyModality::Restrictive => restrictive_using.push(outcome),
                }
            }
        }

        // PostgreSQL & SQL Server combination: at least one permissive policy (if any exist) must pass (OR),
        // AND every restrictive policy must pass (AND).
        let perm_vis = if permissive_using.is_empty() {
            if res.attributes.rls_enabled && !restrictive_using.is_empty() {
                // PostgreSQL requires at least one permissive policy before restrictive policies can allow rows.
                traces.push(sim_text!(
                    "services.security_simulator.policy_lab.trace.restrictive_policies_exist_without_permissive_policy",
                    "Only restrictive policies exist without any permissive policy; zero rows pass."
                ));
                PredicateEval::False
            } else {
                PredicateEval::True
            }
        } else {
            permissive_using
                .into_iter()
                .fold(PredicateEval::False, PredicateEval::or)
        };
        let vis = restrictive_using
            .into_iter()
            .fold(perm_vis, PredicateEval::and);

        let write_eval = scenario.synthetic_proposed_row.as_ref().map(|new_row| {
            let write_env = EvalEnvironment {
                principal: scenario.principal.as_str(),
                login,
                active_roles: &closure.active_roles,
                session: &scenario.session,
                row: new_row,
            };
            let mut perm_check = Vec::new();
            let mut rest_check = Vec::new();
            for pol in &applicable_policies {
                let check_expr = pol
                    .check_predicate
                    .as_ref()
                    .or(pol.using_predicate.as_ref());
                if let Some(expr) = check_expr {
                    let out = evaluate_predicate_static(expr, &write_env);
                    traces.push(sim_text!(
                        "services.security_simulator.policy_lab.trace.policy_check_block",
                        "Policy '{policy}' ({modality} WITH CHECK/BLOCK): {predicate} -> {result}",
                        policy = pol.name,
                        modality = format!("{:?}", pol.modality),
                        predicate = expr,
                        result = format!("{:?}", out)
                    ));
                    match pol.modality {
                        PolicyModality::Permissive => perm_check.push(out),
                        PolicyModality::Restrictive => rest_check.push(out),
                    }
                }
            }
            let base_perm = if perm_check.is_empty() {
                PredicateEval::True
            } else {
                perm_check
                    .into_iter()
                    .fold(PredicateEval::False, PredicateEval::or)
            };
            let new_row_ok = rest_check.into_iter().fold(base_perm, PredicateEval::and);
            if scenario.action.0.eq_ignore_ascii_case("UPDATE") {
                vis.clone().and(new_row_ok)
            } else {
                new_row_ok
            }
        });

        let row_outcome = match &vis {
            PredicateEval::True => DataOutcome::FilteredRows,
            PredicateEval::False | PredicateEval::Null => DataOutcome::NoRows,
            PredicateEval::Unknown { .. } => DataOutcome::Unknown,
        };
        (vis, write_eval, row_outcome)
    };

    // Row policies only matter once the statement itself is authorized. When that authorization
    // is not a definite ALLOWED, the row result cannot be more certain than it is.
    let (row_visibility, write_acceptance, effective_row_outcome) = match base_decision
        .authorization
    {
        Outcome::Allowed | Outcome::Denied => {
            (row_visibility, write_acceptance, effective_row_outcome)
        }
        Outcome::Conditional => {
            let reason = sim_text!(
                "services.security_simulator.policy_lab.trace.conditional_authorization_rows_unknown",
                "Statement authorization is conditional, so rows that pass the row policies are visible only if that condition holds."
            );
            traces.push(reason.clone());
            let cap = |eval: PredicateEval| match eval {
                PredicateEval::True => PredicateEval::Unknown {
                    reason: reason.to_string(),
                },
                other => other,
            };
            let outcome = match effective_row_outcome {
                DataOutcome::FullRows | DataOutcome::FilteredRows => DataOutcome::Unknown,
                other => other,
            };
            (cap(row_visibility), write_acceptance.map(cap), outcome)
        }
        Outcome::Unknown | Outcome::Error | Outcome::NotApplicable => {
            let reason = format!(
                "Statement authorization is {}, so row visibility cannot be determined.",
                base_decision.authorization.code()
            );
            traces.push(sim_text!(
                "services.security_simulator.policy_lab.trace.authorization_not_decided_rows_unknown",
                "Statement authorization is {outcome}, so row visibility cannot be determined.",
                outcome = base_decision.authorization.code()
            ));
            let unknown = PredicateEval::Unknown { reason };
            (
                unknown.clone(),
                write_acceptance.map(|_| unknown),
                DataOutcome::Unknown,
            )
        }
    };

    for mask in &snapshot.masks {
        if mask.resource == scenario.resource && !masked_columns.contains(&mask.column) {
            let bypassed = mask
                .unmask_roles
                .iter()
                .any(|r| closure.active_roles.contains(r));
            if !bypassed {
                masked_columns.push(mask.column.clone());
            }
        }
    }

    let vis_ok = scenario
        .expected_visibility
        .as_ref()
        .is_none_or(|exp| expectation_met(exp, &row_visibility));
    let write_ok = scenario
        .expected_write_acceptance
        .as_ref()
        .is_none_or(|exp| {
            write_acceptance
                .as_ref()
                .is_some_and(|w| expectation_met(exp, w))
        });

    PolicyLabResult {
        scenario_id: scenario.id.clone(),
        scenario_name: scenario.name.clone(),
        authorization: base_decision.authorization,
        rls_applicable: rls_active_on_object && bypass_reason.is_none(),
        rls_bypassed_reason: bypass_reason,
        row_visibility,
        write_acceptance,
        effective_row_outcome,
        masked_columns,
        cross_tenant_bypass_warnings,
        matched_expectations: vis_ok && write_ok,
        policy_traces: traces,
    }
}

/// Compares an expected predicate result with the evaluated one. `Null` and `False` both hide
/// the row and both fail a WITH CHECK, so either meets an expectation of the other. An `Unknown`
/// result meets only an `Unknown` expectation, whatever its reason.
fn expectation_met(expected: &PredicateEval, actual: &PredicateEval) -> bool {
    match (expected, actual) {
        (PredicateEval::Unknown { .. }, PredicateEval::Unknown { .. }) => true,
        (PredicateEval::Unknown { .. }, _) | (_, PredicateEval::Unknown { .. }) => false,
        _ => expected.is_truthy() == actual.is_truthy(),
    }
}

const TENANT_A: &str = "1";
const TENANT_B: &str = "2";

/// Builds the standard multi-tenant isolation test suite for a table and tenant column.
///
/// Tenants A and B are `'1'` and `'2'`: numeric text compares equal to an
/// integer tenant column and survives a `::int` cast in the predicate, and it
/// still works for text tenant columns.
pub fn build_standard_tenant_scenarios(
    resource: &NativeId,
    tenant_column: &str,
    session_key: &str,
    tenant_user: &NativeId,
    owner_principal: Option<&NativeId>,
    admin_principal: Option<&NativeId>,
) -> Vec<PolicyLabScenario> {
    let mut row_b = BTreeMap::new();
    row_b.insert(
        tenant_column.to_string(),
        PredicateValue::Text(TENANT_B.to_string()),
    );

    let mut row_a = BTreeMap::new();
    row_a.insert(
        tenant_column.to_string(),
        PredicateValue::Text(TENANT_A.to_string()),
    );

    let mut row_null = BTreeMap::new();
    row_null.insert(tenant_column.to_string(), PredicateValue::Null);

    let mut sess_a = SessionContext {
        tenant_id: Some(TENANT_A.to_string()),
        ..Default::default()
    };
    sess_a
        .attributes
        .insert(session_key.to_string(), TENANT_A.to_string());

    let mut sess_pooled = SessionContext::default();
    sess_pooled
        .pooled_dirty_attributes
        .insert(session_key.to_string(), TENANT_B.to_string());

    let mut suite = vec![
        PolicyLabScenario {
            id: "tenant_a_reads_own".to_string(),
            name: "Tenant A reads Tenant A row".to_string(),
            description: "Authorized tenant context matches row tenant identifier.".to_string(),
            principal: tenant_user.clone(),
            resource: resource.clone(),
            action: NativeAction::new("SELECT"),
            session: sess_a.clone(),
            synthetic_existing_row: row_a.clone(),
            synthetic_proposed_row: None,
            expected_visibility: Some(PredicateEval::True),
            expected_write_acceptance: None,
        },
        PolicyLabScenario {
            id: "tenant_a_reads_tenant_b".to_string(),
            name: "Tenant A attempts Tenant B read".to_string(),
            description: "Cross-tenant read must be filtered out by row policy.".to_string(),
            principal: tenant_user.clone(),
            resource: resource.clone(),
            action: NativeAction::new("SELECT"),
            session: sess_a.clone(),
            synthetic_existing_row: row_b.clone(),
            synthetic_proposed_row: Some(row_b.clone()),
            expected_visibility: Some(PredicateEval::False),
            expected_write_acceptance: Some(PredicateEval::False),
        },
        PolicyLabScenario {
            id: "null_tenant_row".to_string(),
            name: "Null tenant column value".to_string(),
            description: "Row with NULL tenant column tested under Tenant A context.".to_string(),
            principal: tenant_user.clone(),
            resource: resource.clone(),
            action: NativeAction::new("SELECT"),
            session: sess_a,
            synthetic_existing_row: row_null,
            synthetic_proposed_row: None,
            // `NULL = '1'` is NULL, not FALSE; the row is hidden either way.
            expected_visibility: Some(PredicateEval::Null),
            expected_write_acceptance: None,
        },
        PolicyLabScenario {
            id: "absent_tenant_context".to_string(),
            name: "Absent tenant session context".to_string(),
            description: "Session without tenant attribute set.".to_string(),
            principal: tenant_user.clone(),
            resource: resource.clone(),
            action: NativeAction::new("SELECT"),
            session: SessionContext::default(),
            synthetic_existing_row: row_a,
            synthetic_proposed_row: None,
            expected_visibility: Some(PredicateEval::False),
            expected_write_acceptance: None,
        },
        PolicyLabScenario {
            id: "pooled_connection_reuse".to_string(),
            name: "Pooled connection reuse with stale attribute".to_string(),
            description: "Simulates unreset session state from a prior Tenant B checkout."
                .to_string(),
            principal: tenant_user.clone(),
            resource: resource.clone(),
            action: NativeAction::new("SELECT"),
            session: sess_pooled,
            synthetic_existing_row: row_b.clone(),
            synthetic_proposed_row: None,
            expected_visibility: None,
            expected_write_acceptance: None,
        },
    ];

    if let Some(owner) = owner_principal {
        suite.push(PolicyLabScenario {
            id: "table_owner_context".to_string(),
            name: "Table owner bypass check".to_string(),
            description: "Checks whether table owner bypasses RLS when FORCE RLS is off."
                .to_string(),
            principal: owner.clone(),
            resource: resource.clone(),
            action: NativeAction::new("SELECT"),
            session: SessionContext::default(),
            synthetic_existing_row: row_b.clone(),
            synthetic_proposed_row: None,
            expected_visibility: None,
            expected_write_acceptance: None,
        });
    }

    if let Some(admin) = admin_principal {
        suite.push(PolicyLabScenario {
            id: "admin_context".to_string(),
            name: "Administrative principal check".to_string(),
            description: "Verifies superuser/sysadmin bypasses are explicitly surfaced."
                .to_string(),
            principal: admin.clone(),
            resource: resource.clone(),
            action: NativeAction::new("SELECT"),
            session: SessionContext::default(),
            synthetic_existing_row: row_b,
            synthetic_proposed_row: None,
            expected_visibility: Some(PredicateEval::True),
            expected_write_acceptance: None,
        });
    }

    suite
}

pub fn import_scenarios_json(json_text: &str) -> Result<Vec<PolicyLabScenario>, String> {
    serde_json::from_str(json_text).map_err(|e| format!("Invalid scenario JSON: {e}"))
}

/// Imports flat CSV rows: `id,name,principal,resource,action,tenant_id,tenant_column,row_tenant_value`.
pub fn import_scenarios_csv(csv_text: &str) -> Result<Vec<PolicyLabScenario>, String> {
    let normalized = csv_text.replace("\r\n", "\n");
    let mut lines = normalized.lines().filter(|l| !l.trim().is_empty());
    let Some(header) = lines.next() else {
        return Ok(Vec::new());
    };
    let cols: Vec<&str> = header.split(',').map(str::trim).collect();
    if cols.len() < 5 {
        return Err("CSV requires at least id,name,principal,resource,action columns".to_string());
    }
    let mut out = Vec::new();
    for (idx, line) in lines.enumerate() {
        let fields = parse_csv_line(line);
        if fields.len() < 5 {
            return Err(format!("CSV row {} has fewer than 5 fields", idx + 2));
        }
        let tenant_id = fields.get(5).map(|s| s.trim()).filter(|s| !s.is_empty());
        let tenant_col = fields
            .get(6)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("tenant_id");
        let row_val = fields.get(7).map(|s| s.trim()).unwrap_or("");
        let mut row = BTreeMap::new();
        row.insert(
            tenant_col.to_string(),
            if row_val.is_empty() || row_val.eq_ignore_ascii_case("NULL") {
                PredicateValue::Null
            } else {
                PredicateValue::Text(row_val.to_string())
            },
        );
        let mut session = SessionContext::default();
        if let Some(tid) = tenant_id {
            session.tenant_id = Some(tid.to_string());
            session
                .attributes
                .insert("app.tenant_id".to_string(), tid.to_string());
            session
                .attributes
                .insert("TenantId".to_string(), tid.to_string());
        }
        out.push(PolicyLabScenario {
            id: fields[0].trim().to_string(),
            name: fields[1].trim().to_string(),
            description: "Imported CSV policy scenario".to_string(),
            principal: NativeId::new(fields[2].trim()),
            resource: NativeId::new(fields[3].trim()),
            action: NativeAction::new(fields[4].trim()),
            session,
            synthetic_existing_row: row,
            synthetic_proposed_row: None,
            expected_visibility: None,
            expected_write_acceptance: None,
        });
    }
    Ok(out)
}

pub fn export_results_csv(results: &[PolicyLabResult]) -> String {
    let mut out = String::from(
        "scenario_id,scenario_name,authorization,rls_applicable,row_visibility,write_acceptance,row_outcome,masked_columns,matched_expectations\n",
    );
    for r in results {
        let vis = match &r.row_visibility {
            PredicateEval::True => "true".to_string(),
            PredicateEval::False => "false".to_string(),
            PredicateEval::Null => "null".to_string(),
            PredicateEval::Unknown { reason } => format!("unknown: {reason}"),
        };
        let wr = match &r.write_acceptance {
            Some(PredicateEval::True) => "true".to_string(),
            Some(PredicateEval::False) => "false".to_string(),
            Some(PredicateEval::Null) => "null".to_string(),
            Some(PredicateEval::Unknown { reason }) => format!("unknown: {reason}"),
            None => String::new(),
        };
        let row = [
            csv_escape(&r.scenario_id),
            csv_escape(&r.scenario_name),
            csv_escape(r.authorization.code()),
            r.rls_applicable.to_string(),
            csv_escape(&vis),
            csv_escape(&wr),
            csv_escape(r.effective_row_outcome.code()),
            csv_escape(&r.masked_columns.join(";")),
            r.matched_expectations.to_string(),
        ];
        out.push_str(&row.join(","));
        out.push('\n');
    }
    out
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    current.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == ',' {
            fields.push(current);
            current = String::new();
        } else {
            current.push(c);
        }
    }
    fields.push(current);
    fields
}

fn csv_escape(val: &str) -> String {
    let safe = if matches!(val.as_bytes().first(), Some(b'=' | b'+' | b'-' | b'@')) {
        format!("'{val}")
    } else {
        val.to_string()
    };
    if safe.contains(',') || safe.contains('"') || safe.contains('\n') {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}
