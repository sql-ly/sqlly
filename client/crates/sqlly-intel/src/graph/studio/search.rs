//! The Studio search bar (spec §7): structured tokens (`Customer 42`,
//! `Employee where Department = Finance`) parsed against the schema into a
//! [`super::ir::SearchSpec`], plus autocomplete suggestions. Not Cypher or
//! T-SQL. Owned by slice S2.
//!
//! Grammar (keywords and names are case-insensitive):
//!
//! ```text
//! search  := type [keys] [filter]
//! type    := word | [quoted name] | "quoted name"
//! keys    := value ("," value)*                      Customer 42, Order 7, 3
//! filter  := "where" expr | property op value ...    Product name ~ choc
//! expr    := and ("or" and)*
//! and     := unary ("and" unary)*
//! unary   := "not" unary | "(" expr ")" | compare
//! compare := property op value | property "is" ["not"] "null"
//! op      := = | != | <> | < | <= | > | >= | ~ (contains) | ^ (starts with)
//! value   := 'text' | "text" | number | date | null | true | false | words
//! ```
//!
//! Type and property names resolve against the [`StudioSchema`] and come out
//! with the schema's spelling, so the compiler only ever quotes validated
//! identifiers (G16). Values are typed by the column they compare with and
//! stay values (G17): nothing here builds SQL.

use super::identity::KeyValue;
use super::ir::{CompareOp, DEFAULT_SEARCH_LIMIT, Limits, Predicate, SearchSpec};
use super::relational::{ValueKind, key_value_for, looks_temporal, value_kind};
use super::schema::{NodeTypeDef, PropertyInfo, StudioSchema, TypeId};
use serde_json::Value;
use sqlly_lang::graph::name_eq;
use std::fmt;
use std::ops::Range;

/// Deepest parenthesis / `not` nesting accepted.
const MAX_DEPTH: usize = 32;

/// A parse or resolution error, pointing at the offending token (byte span
/// into the search text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchError {
    pub message: String,
    pub span: Range<usize>,
}

impl SearchError {
    fn new(message: impl Into<String>, span: Range<usize>) -> Self {
        Self {
            message: message.into(),
            span,
        }
    }
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (at {})", self.message, self.span.start)
    }
}

impl std::error::Error for SearchError {}

/// Shown next to the search before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchWarning {
    /// The predicate cannot use an index (`~` contains, or a column that is
    /// not the leading column of any index): the server scans the table.
    BroadScan {
        property: String,
        span: Range<usize>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedSearch {
    pub spec: SearchSpec,
    pub warnings: Vec<SearchWarning>,
}

impl ParsedSearch {
    pub fn broad_scan(&self) -> bool {
        self.warnings
            .iter()
            .any(|w| matches!(w, SearchWarning::BroadScan { .. }))
    }
}

// ---- lexer ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// Bare word: a name, a keyword or unquoted text.
    Word(String),
    /// `[name]` or `` `name` ``.
    QIdent(String),
    /// `'text'` or `"text"`.
    Str(String),
    /// Plain decimal number, as typed.
    Num(String),
    Op(CompareOp),
    Comma,
    LParen,
    RParen,
}

#[derive(Debug, Clone, PartialEq)]
struct Token {
    tok: Tok,
    span: Range<usize>,
    /// A quoted token without its closing quote (lenient lexing only).
    open: bool,
}

const KEYWORDS: [&str; 8] = ["where", "and", "or", "not", "is", "null", "true", "false"];

fn is_keyword(w: &str) -> bool {
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(w))
}

impl Token {
    fn keyword(&self, k: &str) -> bool {
        matches!(&self.tok, Tok::Word(w) if w.eq_ignore_ascii_case(k))
    }

    /// Text usable as a type or property name.
    fn name(&self) -> Option<&str> {
        match &self.tok {
            Tok::Word(w) if !is_keyword(w) => Some(w),
            Tok::QIdent(s) | Tok::Str(s) => Some(s),
            _ => None,
        }
    }

    fn is_value(&self) -> bool {
        match &self.tok {
            Tok::Str(_) | Tok::Num(_) => true,
            Tok::Word(w) => {
                !is_keyword(w)
                    || ["null", "true", "false"]
                        .iter()
                        .any(|k| k.eq_ignore_ascii_case(w))
            }
            _ => false,
        }
    }
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '$' | '#' | '@' | '-')
}

fn lex(text: &str, lenient: bool) -> Result<Vec<Token>, SearchError> {
    let mut out = Vec::new();
    let mut it = text.char_indices().peekable();
    while let Some(&(i, c)) = it.peek() {
        if c.is_whitespace() {
            it.next();
            continue;
        }
        let single = |tok: Tok, len: usize| Token {
            tok,
            span: i..i + len,
            open: false,
        };
        match c {
            ',' => {
                it.next();
                out.push(single(Tok::Comma, 1));
            }
            '(' => {
                it.next();
                out.push(single(Tok::LParen, 1));
            }
            ')' => {
                it.next();
                out.push(single(Tok::RParen, 1));
            }
            '=' | '!' | '<' | '>' | '~' | '^' => {
                it.next();
                let next = it.peek().map(|&(_, n)| n);
                let (op, len) = match (c, next) {
                    ('=', Some('=')) => (Some(CompareOp::Eq), 2),
                    ('=', _) => (Some(CompareOp::Eq), 1),
                    ('!', Some('=')) => (Some(CompareOp::NotEq), 2),
                    ('<', Some('>')) => (Some(CompareOp::NotEq), 2),
                    ('<', Some('=')) => (Some(CompareOp::LtEq), 2),
                    ('<', _) => (Some(CompareOp::Lt), 1),
                    ('>', Some('=')) => (Some(CompareOp::GtEq), 2),
                    ('>', _) => (Some(CompareOp::Gt), 1),
                    ('~', _) => (Some(CompareOp::Contains), 1),
                    ('^', _) => (Some(CompareOp::StartsWith), 1),
                    _ => (None, 1),
                };
                if len == 2 {
                    it.next();
                }
                match op {
                    Some(op) => out.push(single(Tok::Op(op), len)),
                    None if lenient => {}
                    None => return Err(SearchError::new("`!` must be followed by `=`", i..i + 1)),
                }
            }
            '\'' | '"' | '[' | '`' => {
                it.next();
                let close = if c == '[' { ']' } else { c };
                let mut s = String::new();
                let mut end = None;
                while let Some((j, ch)) = it.next() {
                    if ch == close {
                        if it.peek().map(|&(_, n)| n) == Some(close) {
                            it.next();
                            s.push(close);
                            continue;
                        }
                        end = Some(j + ch.len_utf8());
                        break;
                    }
                    s.push(ch);
                }
                let tok = if matches!(c, '[' | '`') {
                    Tok::QIdent(s)
                } else {
                    Tok::Str(s)
                };
                match end {
                    Some(e) => out.push(Token {
                        tok,
                        span: i..e,
                        open: false,
                    }),
                    None if lenient => out.push(Token {
                        tok,
                        span: i..text.len(),
                        open: true,
                    }),
                    None => {
                        return Err(SearchError::new(
                            format!("missing closing {close}"),
                            i..text.len(),
                        ));
                    }
                }
            }
            c if word_char(c) || c == '+' => {
                let mut end = i;
                let mut first = true;
                while let Some(&(j, ch)) = it.peek() {
                    if word_char(ch) || (ch == ':' && !first) || (first && ch == '+') {
                        end = j + ch.len_utf8();
                        it.next();
                        first = false;
                    } else {
                        break;
                    }
                }
                let w = &text[i..end];
                let tok = if super::sqltext::is_decimal(w) {
                    Tok::Num(w.to_string())
                } else {
                    Tok::Word(w.to_string())
                };
                out.push(Token {
                    tok,
                    span: i..end,
                    open: false,
                });
            }
            other => {
                it.next();
                if !lenient {
                    return Err(SearchError::new(
                        format!("unexpected `{other}`"),
                        i..i + other.len_utf8(),
                    ));
                }
            }
        }
    }
    Ok(out)
}

// ---- parser -----------------------------------------------------------

/// Small edit distance for "did you mean".
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.to_lowercase().chars().collect();
    let b: Vec<char> = b.to_lowercase().chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn did_you_mean<'a>(want: &str, names: impl Iterator<Item = &'a str>) -> String {
    let best = names
        .map(|n| (distance(want, n), n))
        .filter(|(d, n)| *d <= 2.max(n.len() / 3))
        .min_by_key(|(d, _)| *d);
    match best {
        Some((_, n)) => format!("; did you mean `{n}`?"),
        None => String::new(),
    }
}

struct Parser<'a> {
    node: &'a NodeTypeDef,
    toks: &'a [Token],
    pos: usize,
    text_len: usize,
    warnings: Vec<SearchWarning>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.toks.get(self.pos)
    }

    fn eof_span(&self) -> Range<usize> {
        self.text_len..self.text_len
    }

    fn expr(&mut self, depth: usize) -> Result<Predicate, SearchError> {
        let mut parts = vec![self.and(depth)?];
        while self.peek().is_some_and(|t| t.keyword("or")) {
            self.pos += 1;
            parts.push(self.and(depth)?);
        }
        Ok(if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            Predicate::Or(parts)
        })
    }

    fn and(&mut self, depth: usize) -> Result<Predicate, SearchError> {
        let mut parts = vec![self.unary(depth)?];
        while self.peek().is_some_and(|t| t.keyword("and")) {
            self.pos += 1;
            parts.push(self.unary(depth)?);
        }
        Ok(if parts.len() == 1 {
            parts.pop().unwrap()
        } else {
            Predicate::And(parts)
        })
    }

    fn unary(&mut self, depth: usize) -> Result<Predicate, SearchError> {
        let Some(t) = self.peek() else {
            return Err(SearchError::new(
                format!("expected a property of {}", self.node.name),
                self.eof_span(),
            ));
        };
        if depth >= MAX_DEPTH {
            return Err(SearchError::new(
                "the filter is nested too deeply",
                t.span.clone(),
            ));
        }
        if t.keyword("not") {
            self.pos += 1;
            return Ok(Predicate::Not(Box::new(self.unary(depth + 1)?)));
        }
        if t.tok == Tok::LParen {
            self.pos += 1;
            let inner = self.expr(depth + 1)?;
            match self.peek() {
                Some(c) if c.tok == Tok::RParen => {
                    self.pos += 1;
                    Ok(inner)
                }
                Some(c) => Err(SearchError::new("expected `)`", c.span.clone())),
                None => Err(SearchError::new("missing `)`", t.span.clone())),
            }
        } else {
            self.compare()
        }
    }

    fn property(&self, t: &Token) -> Result<&'a PropertyInfo, SearchError> {
        let Some(name) = t.name() else {
            return Err(SearchError::new(
                format!("expected a property of {}", self.node.name),
                t.span.clone(),
            ));
        };
        self.node.property(name).ok_or_else(|| {
            SearchError::new(
                format!(
                    "`{name}` is not a property of {}{}",
                    self.node.name,
                    did_you_mean(name, self.node.properties.iter().map(|p| p.name.as_str()))
                ),
                t.span.clone(),
            )
        })
    }

    fn compare(&mut self) -> Result<Predicate, SearchError> {
        let pt = &self.toks[self.pos];
        let prop = self.property(pt)?;
        self.pos += 1;
        let Some(op_tok) = self.peek() else {
            return Err(SearchError::new(
                format!("expected an operator after `{}`", prop.name),
                self.eof_span(),
            ));
        };
        let compare = |op: CompareOp, value: Value| Predicate::Compare {
            alias: String::new(),
            property: prop.name.clone(),
            op,
            value,
        };
        if op_tok.keyword("is") {
            self.pos += 1;
            let negate = self.peek().is_some_and(|t| t.keyword("not"));
            if negate {
                self.pos += 1;
            }
            return match self.peek() {
                Some(t) if t.keyword("null") => {
                    self.pos += 1;
                    self.warn(prop, CompareOp::IsNull, pt.span.start..t.span.end);
                    Ok(compare(
                        if negate {
                            CompareOp::IsNotNull
                        } else {
                            CompareOp::IsNull
                        },
                        Value::Null,
                    ))
                }
                Some(t) => Err(SearchError::new("expected `null`", t.span.clone())),
                None => Err(SearchError::new("expected `null`", self.eof_span())),
            };
        }
        let Tok::Op(op) = op_tok.tok else {
            return Err(SearchError::new(
                format!(
                    "expected an operator (=, !=, <, >, ~, ^) after `{}`",
                    prop.name
                ),
                op_tok.span.clone(),
            ));
        };
        self.pos += 1;
        let (vtext, vtok, vspan) = self.value()?;
        let kind = prop.data_type.as_deref().map(value_kind);
        if vtok.keyword("null") {
            let op = match op {
                CompareOp::Eq => CompareOp::IsNull,
                CompareOp::NotEq => CompareOp::IsNotNull,
                _ => {
                    return Err(SearchError::new(
                        "NULL can only be compared with = or !=",
                        vspan,
                    ));
                }
            };
            self.warn(prop, op, pt.span.start..vspan.end);
            return Ok(compare(op, Value::Null));
        }
        if matches!(op, CompareOp::Contains | CompareOp::StartsWith)
            && !matches!(kind, None | Some(ValueKind::Text | ValueKind::Other))
        {
            return Err(SearchError::new(
                format!(
                    "`{}` needs a text property; `{}` is {}",
                    if op == CompareOp::Contains { "~" } else { "^" },
                    prop.name,
                    prop.data_type.as_deref().unwrap_or("not text")
                ),
                op_tok.span.clone(),
            ));
        }
        let value = typed_value(prop, kind, &vtext, vtok, vspan.clone())?;
        self.warn(prop, op, pt.span.start..vspan.end);
        Ok(compare(op, value))
    }

    /// One value: a quoted string, a number, a keyword literal, or a run of
    /// bare words (`Human Resources`) up to the next keyword or symbol.
    fn value(&mut self) -> Result<(String, &'a Token, Range<usize>), SearchError> {
        let Some(t) = self.peek() else {
            return Err(SearchError::new("expected a value", self.eof_span()));
        };
        if !t.is_value() {
            return Err(SearchError::new("expected a value", t.span.clone()));
        }
        self.pos += 1;
        match &t.tok {
            Tok::Word(w) if !is_keyword(w) => {
                let mut text = w.clone();
                let mut end = t.span.end;
                while let Some(n) = self.peek() {
                    match &n.tok {
                        Tok::Word(w2) if !is_keyword(w2) => {
                            text.push(' ');
                            text.push_str(w2);
                            end = n.span.end;
                            self.pos += 1;
                        }
                        Tok::Num(n2) => {
                            text.push(' ');
                            text.push_str(n2);
                            end = n.span.end;
                            self.pos += 1;
                        }
                        _ => break,
                    }
                }
                Ok((text, t, t.span.start..end))
            }
            Tok::Word(w) | Tok::Str(w) | Tok::Num(w) => Ok((w.clone(), t, t.span.clone())),
            _ => unreachable!("is_value"),
        }
    }

    fn warn(&mut self, prop: &PropertyInfo, op: CompareOp, span: Range<usize>) {
        let broad = op == CompareOp::Contains || !prop.indexed;
        if broad
            && !self
                .warnings
                .iter()
                .any(|SearchWarning::BroadScan { property, .. }| name_eq(property, &prop.name))
        {
            self.warnings.push(SearchWarning::BroadScan {
                property: prop.name.clone(),
                span,
            });
        }
    }
}

fn number_value(text: &str) -> Option<Value> {
    if let Ok(i) = text.parse::<i64>() {
        return Some(Value::from(i));
    }
    if !super::sqltext::is_decimal(text) {
        return None;
    }
    text.parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
        .map(Value::Number)
}

/// Type a filter value by its column. Unknown column types follow the token:
/// numbers stay numbers, everything else is text.
fn typed_value(
    prop: &PropertyInfo,
    kind: Option<ValueKind>,
    text: &str,
    tok: &Token,
    span: Range<usize>,
) -> Result<Value, SearchError> {
    let bad = |what: &str| {
        SearchError::new(
            format!(
                "`{text}` is not {what}; `{}` is {}",
                prop.name,
                prop.data_type.as_deref().unwrap_or("?")
            ),
            span.clone(),
        )
    };
    let kind = match kind {
        Some(k) => k,
        None => {
            return Ok(match &tok.tok {
                Tok::Num(n) => number_value(n).unwrap_or_else(|| Value::String(n.clone())),
                Tok::Word(w) if w.eq_ignore_ascii_case("true") => Value::Bool(true),
                Tok::Word(w) if w.eq_ignore_ascii_case("false") => Value::Bool(false),
                _ => Value::String(text.to_string()),
            });
        }
    };
    match kind {
        ValueKind::Int | ValueKind::Decimal | ValueKind::Float => {
            number_value(text).ok_or_else(|| bad("a number"))
        }
        ValueKind::Bool => match text.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(Value::Bool(true)),
            "false" | "0" | "no" => Ok(Value::Bool(false)),
            _ => Err(bad("true or false")),
        },
        ValueKind::Temporal => {
            if looks_temporal(text) {
                Ok(Value::String(text.to_string()))
            } else {
                Err(bad("a date (use 2024-11-01)"))
            }
        }
        ValueKind::Uuid => match key_value_for(ValueKind::Uuid, text) {
            Some(KeyValue::Uuid(u)) => Ok(Value::String(u)),
            _ => Err(bad("a uuid")),
        },
        ValueKind::Text | ValueKind::Bytes | ValueKind::Other => {
            Ok(Value::String(text.to_string()))
        }
    }
}

fn type_not_found(schema: &StudioSchema, t: &Token, name: &str) -> SearchError {
    let with_prop: Vec<&str> = schema
        .node_types
        .iter()
        .filter(|n| n.property(name).is_some())
        .map(|n| n.name.as_str())
        .take(3)
        .collect();
    let message = if !with_prop.is_empty() {
        format!(
            "start with an entity type: `{} {name} ...` ({name} is a property, not a type)",
            with_prop[0]
        )
    } else {
        format!(
            "no entity type `{name}`{}",
            did_you_mean(name, schema.node_types.iter().map(|n| n.name.as_str()))
        )
    };
    SearchError::new(message, t.span.clone())
}

/// Parse one search against `schema`.
pub fn parse_search(schema: &StudioSchema, text: &str) -> Result<ParsedSearch, SearchError> {
    let toks = lex(text, false)?;
    let Some(first) = toks.first() else {
        return Err(SearchError::new(
            "type an entity type and a key or filter, e.g. `Customer 42`",
            0..0,
        ));
    };
    let Some(type_name) = first.name() else {
        return Err(SearchError::new(
            "start with an entity type, e.g. `Customer 42`",
            first.span.clone(),
        ));
    };
    let node = schema
        .find_node_type(type_name)
        .ok_or_else(|| type_not_found(schema, first, type_name))?;
    let mut p = Parser {
        node,
        toks: &toks,
        pos: 1,
        text_len: text.len(),
        warnings: Vec::new(),
    };

    let mut key = None;
    let mut filter = None;
    let starts_filter = |p: &Parser<'_>| -> bool {
        let Some(t) = p.peek() else { return false };
        if t.keyword("not") || t.tok == Tok::LParen {
            return true;
        }
        let next = p.toks.get(p.pos + 1);
        t.name().is_some()
            && node.property(t.name().unwrap_or_default()).is_some()
            && next.is_some_and(|n| matches!(n.tok, Tok::Op(_)) || n.keyword("is"))
    };

    if let Some(t) = p.peek()
        && !t.keyword("where")
        && !starts_filter(&p)
    {
        key = Some(parse_keys(&mut p)?);
    }
    if let Some(t) = p.peek() {
        if t.keyword("where") || (key.is_some() && t.keyword("and")) {
            p.pos += 1;
            filter = Some(p.expr(0)?);
        } else if key.is_none() {
            filter = Some(p.expr(0)?);
        }
    }
    if let Some(t) = p.peek() {
        return Err(SearchError::new(
            match t.tok {
                Tok::RParen => "unmatched `)`".to_string(),
                _ => "expected `and`, `or` or the end of the search".to_string(),
            },
            t.span.clone(),
        ));
    }
    Ok(ParsedSearch {
        spec: SearchSpec {
            node_type: node.id.clone(),
            key,
            filter,
            limits: Limits {
                rows: DEFAULT_SEARCH_LIMIT,
                ..Limits::default()
            },
        },
        warnings: p.warnings,
    })
}

fn parse_keys(p: &mut Parser<'_>) -> Result<Vec<KeyValue>, SearchError> {
    let node = p.node;
    let mut vals: Vec<(String, &Token)> = Vec::new();
    let start = p.peek().map(|t| t.span.start).unwrap_or(p.text_len);
    loop {
        let Some(t) = p.peek() else {
            return Err(SearchError::new("expected a key value", p.eof_span()));
        };
        match &t.tok {
            Tok::Str(s) | Tok::Num(s) => vals.push((s.clone(), t)),
            Tok::Word(w) if !is_keyword(w) => vals.push((w.clone(), t)),
            Tok::Word(w) if w.eq_ignore_ascii_case("true") || w.eq_ignore_ascii_case("false") => {
                vals.push((w.clone(), t))
            }
            _ => {
                return Err(SearchError::new(
                    format!(
                        "expected a key value or `where` after {}{}",
                        node.name,
                        if t.name().is_some() {
                            did_you_mean(
                                t.name().unwrap_or_default(),
                                node.properties.iter().map(|p| p.name.as_str()),
                            )
                        } else {
                            String::new()
                        }
                    ),
                    t.span.clone(),
                ));
            }
        }
        p.pos += 1;
        if p.peek().is_some_and(|t| t.tok == Tok::Comma) {
            p.pos += 1;
        } else {
            break;
        }
    }
    let end = vals.last().map(|(_, t)| t.span.end).unwrap_or(start);
    if node.key.is_empty() {
        return Err(SearchError::new(
            format!(
                "{} has no primary or unique key; search it with `where`",
                node.name
            ),
            start..end,
        ));
    }
    if vals.len() != node.key.len() {
        return Err(SearchError::new(
            format!(
                "{} is keyed by {} ({}); got {} value{}",
                node.name,
                node.key.len(),
                node.key.join(", "),
                vals.len(),
                if vals.len() == 1 { "" } else { "s" }
            ),
            start..end,
        ));
    }
    node.key
        .iter()
        .zip(vals)
        .map(|(col, (text, t))| {
            let prop = node.property(col);
            let kind = match prop.and_then(|p| p.data_type.as_deref()) {
                Some(ty) => value_kind(ty),
                None if matches!(t.tok, Tok::Num(_)) => {
                    if text.parse::<i64>().is_ok() {
                        ValueKind::Int
                    } else {
                        ValueKind::Decimal
                    }
                }
                None => ValueKind::Text,
            };
            key_value_for(kind, &text).ok_or_else(|| {
                SearchError::new(
                    format!(
                        "`{text}` is not a valid {} for `{col}`",
                        prop.and_then(|p| p.data_type.as_deref()).unwrap_or("key")
                    ),
                    t.span.clone(),
                )
            })
        })
        .collect()
}

// ---- autocomplete -----------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    NodeType,
    Property,
    Operator,
    Keyword,
    Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub kind: SuggestionKind,
    /// What the list shows.
    pub label: String,
    /// What replaces `replace` when accepted (quoted when needed).
    pub insert: String,
    /// Byte range of the search text the suggestion replaces.
    pub replace: Range<usize>,
    pub detail: Option<String>,
}

/// Recently used filter values per (type, property), most recent first.
/// Kept by the UI for the session; never persisted with graph data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecentValues {
    entries: Vec<(TypeId, String, String)>,
}

impl RecentValues {
    const CAP: usize = 200;

    pub fn push(&mut self, type_id: &TypeId, property: &str, value: &str) {
        self.entries
            .retain(|(t, p, v)| !(t == type_id && name_eq(p, property) && v == value));
        self.entries.insert(
            0,
            (type_id.clone(), property.to_string(), value.to_string()),
        );
        self.entries.truncate(Self::CAP);
    }

    /// Remember every literal value of a parsed search.
    pub fn record(&mut self, spec: &SearchSpec) {
        fn walk(p: &Predicate, out: &mut Vec<(String, String)>) {
            match p {
                Predicate::Compare {
                    property, value, ..
                } => {
                    let text = match value {
                        Value::String(s) => s.clone(),
                        Value::Null => return,
                        other => other.to_string(),
                    };
                    out.push((property.clone(), text));
                }
                Predicate::And(ps) | Predicate::Or(ps) => ps.iter().for_each(|p| walk(p, out)),
                Predicate::Not(p) => walk(p, out),
            }
        }
        let mut found = Vec::new();
        if let Some(f) = &spec.filter {
            walk(f, &mut found);
        }
        for (prop, v) in found.into_iter().rev() {
            self.push(&spec.node_type, &prop, &v);
        }
    }

    pub fn values(&self, type_id: &TypeId, property: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(t, p, _)| t == type_id && name_eq(p, property))
            .map(|(_, _, v)| v.as_str())
            .collect()
    }
}

fn quote_name(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_')
        && name.chars().all(word_char)
        && !is_keyword(name);
    if plain {
        name.to_string()
    } else {
        format!("[{}]", name.replace(']', "]]"))
    }
}

fn quote_value(v: &str) -> String {
    let plain = !v.is_empty() && v.chars().all(word_char) && !is_keyword(v);
    if plain {
        v.to_string()
    } else {
        format!("'{}'", v.replace('\'', "''"))
    }
}

fn matches_prefix(candidate: &str, partial: &str) -> bool {
    partial.is_empty()
        || candidate
            .to_lowercase()
            .starts_with(&partial.to_lowercase())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    AfterType,
    Keys,
    Property,
    Operator(usize),
    IsNull,
    Value(usize, Option<CompareOp>),
    AfterValue,
    Dead,
}

/// Autocomplete for the search text with the caret at byte `cursor`.
pub fn suggest(
    schema: &StudioSchema,
    text: &str,
    cursor: usize,
    recent: &RecentValues,
) -> Vec<Suggestion> {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let toks = lex(&text[..cursor], true).unwrap_or_default();
    // The token being typed, if the caret touches its end.
    let (ctx, partial, replace) = match toks.last() {
        Some(t)
            if t.span.end == cursor && (t.open || matches!(t.tok, Tok::Word(_) | Tok::Num(_))) =>
        {
            let p = match &t.tok {
                Tok::Word(s) | Tok::Num(s) | Tok::QIdent(s) | Tok::Str(s) => s.clone(),
                _ => String::new(),
            };
            (&toks[..toks.len() - 1], p, t.span.clone())
        }
        _ => (&toks[..], String::new(), cursor..cursor),
    };
    let mut out = Vec::new();
    let push =
        |out: &mut Vec<Suggestion>, kind, label: &str, insert: String, detail: Option<String>| {
            out.push(Suggestion {
                kind,
                label: label.to_string(),
                insert,
                replace: replace.clone(),
                detail,
            });
        };

    let Some(first) = ctx.first() else {
        let mut types: Vec<&NodeTypeDef> = schema
            .node_types
            .iter()
            .filter(|n| matches_prefix(&n.name, &partial))
            .collect();
        if types.is_empty() && !partial.is_empty() {
            let lower = partial.to_lowercase();
            types = schema
                .node_types
                .iter()
                .filter(|n| n.name.to_lowercase().contains(&lower))
                .collect();
        }
        for n in types {
            let detail = if n.key.is_empty() {
                format!("{} (no key)", n.id)
            } else {
                format!("{} · key {}", n.id, n.key.join(", "))
            };
            push(
                &mut out,
                SuggestionKind::NodeType,
                &n.name,
                quote_name(&n.name),
                Some(detail),
            );
        }
        return out;
    };
    let Some(node) = first.name().and_then(|n| schema.find_node_type(n)) else {
        return out;
    };

    let mut state = State::AfterType;
    let mut i = 1;
    while i < ctx.len() {
        let t = &ctx[i];
        let prop_idx = |t: &Token| {
            t.name()
                .and_then(|n| node.properties.iter().position(|p| name_eq(&p.name, n)))
        };
        state = match state {
            State::AfterType if t.keyword("where") => State::Property,
            State::AfterType | State::Property if t.keyword("not") || t.tok == Tok::LParen => {
                State::Property
            }
            State::Property if prop_idx(t).is_some() => State::Operator(prop_idx(t).unwrap_or(0)),
            // After the type, a property name starts a filter when an
            // operator follows (or nothing yet); otherwise it is a key.
            State::AfterType
                if prop_idx(t).is_some()
                    && ctx
                        .get(i + 1)
                        .is_none_or(|n| matches!(n.tok, Tok::Op(_)) || n.keyword("is")) =>
            {
                State::Operator(prop_idx(t).unwrap_or(0))
            }
            State::AfterType | State::Keys if t.is_value() || t.tok == Tok::Comma => State::Keys,
            State::Keys if t.keyword("where") || t.keyword("and") => State::Property,
            State::Operator(p) => match t.tok {
                Tok::Op(op) => State::Value(p, Some(op)),
                _ if t.keyword("is") => State::IsNull,
                _ => State::Dead,
            },
            State::IsNull if t.keyword("not") => State::IsNull,
            State::IsNull if t.keyword("null") => State::AfterValue,
            State::Value(..) if t.is_value() => State::AfterValue,
            State::AfterValue if t.keyword("and") || t.keyword("or") => State::Property,
            State::AfterValue if t.tok == Tok::RParen => State::AfterValue,
            State::AfterValue
                if matches!(&t.tok, Tok::Word(w) if !is_keyword(w))
                    || matches!(t.tok, Tok::Num(_)) =>
            {
                State::AfterValue
            }
            _ => State::Dead,
        };
        i += 1;
    }

    let props = |out: &mut Vec<Suggestion>| {
        for p in node
            .properties
            .iter()
            .filter(|p| matches_prefix(&p.name, &partial))
        {
            let mut detail = p.data_type.clone().unwrap_or_default();
            if p.indexed {
                detail.push_str(" · indexed");
            }
            push(
                out,
                SuggestionKind::Property,
                &p.name,
                quote_name(&p.name),
                Some(detail),
            );
        }
    };
    let keyword = |out: &mut Vec<Suggestion>, k: &str, detail: &str| {
        if matches_prefix(k, &partial) {
            push(
                out,
                SuggestionKind::Keyword,
                k,
                k.to_string(),
                Some(detail.to_string()),
            );
        }
    };
    match state {
        State::AfterType => {
            if !node.key.is_empty() && partial.is_empty() {
                push(
                    &mut out,
                    SuggestionKind::Keyword,
                    &format!("<{}>", node.key.join(", ")),
                    String::new(),
                    Some("look up by key".into()),
                );
            }
            keyword(&mut out, "where", "filter by properties");
            props(&mut out);
        }
        State::Keys => keyword(&mut out, "where", "add a filter"),
        State::Property => props(&mut out),
        State::Operator(pi) => {
            let text_prop = node.properties[pi]
                .data_type
                .as_deref()
                .is_none_or(|t| matches!(value_kind(t), ValueKind::Text | ValueKind::Other));
            let ops: &[(&str, &str)] = &[
                ("=", "equals"),
                ("!=", "not equal"),
                ("<", "less than"),
                ("<=", "at most"),
                (">", "greater than"),
                (">=", "at least"),
                ("~", "contains (scans)"),
                ("^", "starts with"),
                ("is null", "has no value"),
                ("is not null", "has a value"),
            ];
            for (op, detail) in ops {
                if !text_prop && matches!(*op, "~" | "^") {
                    continue;
                }
                if matches_prefix(op, &partial) {
                    push(
                        &mut out,
                        SuggestionKind::Operator,
                        op,
                        op.to_string(),
                        Some(detail.to_string()),
                    );
                }
            }
        }
        State::IsNull => {
            keyword(&mut out, "null", "");
            keyword(&mut out, "not", "");
        }
        State::Value(pi, _) => {
            let prop = &node.properties[pi];
            for v in recent.values(&node.id, &prop.name) {
                if matches_prefix(v, &partial) {
                    push(
                        &mut out,
                        SuggestionKind::Value,
                        v,
                        quote_value(v),
                        Some("recent".into()),
                    );
                }
            }
            if prop.nullable {
                keyword(&mut out, "null", "no value");
            }
        }
        State::AfterValue => {
            keyword(&mut out, "and", "");
            keyword(&mut out, "or", "");
        }
        State::Dead => {}
    }
    out
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
