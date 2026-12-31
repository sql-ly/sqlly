//! Column lineage from Power Query M: Dataflow Gen2 queries and the import
//! partitions of a semantic model.
//!
//! M is lazy and nothing here runs it. A query is followed while it is made
//! of the navigation and table functions below; any other step makes its
//! result unknown, naming the step.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::build::tsql_home;
use super::graph::{
    Builder, DatasetId, DatasetKind, Evidence, Place, Process, ProcessId, ProcessKind, Site,
    UnknownReason, Usage, shorten,
};
use super::hide::Pivot;
use super::mentions::Extent;
use super::relation::{Field, Gap, Relation, Write};
use super::scope::{Lookup, UseSite, find_in, resolved, whole};
use super::sql::{Routines, SqlReader, read_order};
use crate::definition::DecodedDefinition;
use crate::model::ResourceKey;

const MAX_DEPTH: usize = 60;
/// Steps evaluated inside each other: M names each step after the last, so a
/// long query is a deep one.
const MAX_STEPS_DEEP: usize = 1_000;

// ---- syntax --------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    /// Identifier, possibly dotted (`Table.SelectColumns`).
    Name(String),
    /// `#"quoted"`: never a keyword.
    Quoted(String),
    Str(String),
    Num(String),
    Op(char),
    /// `=>`, `<>`, `<=`, `>=`, `..`, `...`, `??`
    Op2(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
struct Token {
    tok: Tok,
    line: u32,
    from: usize,
    to: usize,
}

/// `#(lf)`, `#(cr)`, `#(tab)`, `#(#)` and `#(000A)` inside a text literal.
fn escapes(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("#(") {
        out.push_str(&rest[..i]);
        let Some(end) = rest[i..].find(')') else {
            break;
        };
        for code in rest[i + 2..i + end].split(',') {
            match code.trim() {
                "lf" => out.push('\n'),
                "cr" => {}
                "tab" => out.push('\t'),
                "#" => out.push('#'),
                hex => {
                    if let Some(c) = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
                        out.push(c);
                    }
                }
            }
        }
        rest = &rest[i + end + 1..];
    }
    out.push_str(rest);
    out
}

fn lex(src: &str) -> Option<Vec<Token>> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1u32;
    // Reads `"…"` with `""` for a quote; returns text and the end.
    let quoted = |at: usize| -> Option<(String, usize)> {
        let mut j = at + 1;
        let mut text = String::new();
        loop {
            let next = src[j..].find('"')? + j;
            text.push_str(&src[j..next]);
            if bytes.get(next + 1) == Some(&b'"') {
                text.push('"');
                j = next + 2;
            } else {
                return Some((text, next + 1));
            }
        }
    };
    while i < bytes.len() {
        let c = src[i..].chars().next()?;
        let from = i;
        let start_line = line;
        let tok = match c {
            '\n' => {
                line += 1;
                i += 1;
                continue;
            }
            c if c.is_whitespace() || c == '\u{feff}' => {
                i += c.len_utf8();
                continue;
            }
            '/' if bytes.get(i + 1) == Some(&b'/') => {
                i += src[i..].find('\n').unwrap_or(src.len() - i);
                continue;
            }
            '/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = src[i..].find("*/")? + 2;
                line += src[i..i + end].matches('\n').count() as u32;
                i += end;
                continue;
            }
            '"' => {
                let (text, end) = quoted(i)?;
                line += src[i..end].matches('\n').count() as u32;
                i = end;
                Tok::Str(escapes(&text))
            }
            '#' if bytes.get(i + 1) == Some(&b'"') => {
                let (text, end) = quoted(i + 1)?;
                i = end;
                Tok::Quoted(escapes(&text))
            }
            c if c.is_alphabetic() || c == '_' || c == '#' => {
                i += c.len_utf8();
                while let Some(c) = src[i..].chars().next() {
                    let dot = c == '.'
                        && src[i + 1..]
                            .chars()
                            .next()
                            .is_some_and(|n| n.is_alphabetic() || n == '_');
                    if c.is_alphanumeric() || c == '_' || dot {
                        i += c.len_utf8();
                    } else {
                        break;
                    }
                }
                Tok::Name(src[from..i].to_string())
            }
            c if c.is_ascii_digit() => {
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric()
                        || (bytes[i] == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)))
                {
                    i += 1;
                }
                Tok::Num(src[from..i].to_string())
            }
            _ => {
                let two = ["...", "=>", "<>", "<=", ">=", "..", "??"]
                    .into_iter()
                    .find(|op| src[i..].starts_with(op));
                match two {
                    Some(op) => {
                        i += op.len();
                        Tok::Op2(op)
                    }
                    None => {
                        i += c.len_utf8();
                        Tok::Op(c)
                    }
                }
            }
        };
        out.push(Token {
            tok,
            line: start_line,
            from,
            to: i,
        });
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq)]
struct M {
    line: u32,
    /// Last line, and where in the text it starts.
    end: u32,
    at: u32,
    /// Source text, for what is shown to the user.
    text: String,
    e: E,
}

#[derive(Clone, Debug, PartialEq)]
enum E {
    Name(String),
    Str(String),
    /// Numbers, `null`, `true`: no column.
    Lit,
    Record(Vec<(String, M)>),
    List(Vec<M>),
    Call(Box<M>, Vec<M>),
    /// `e[Name]`; `[Name]` alone reads the current row.
    Field(Option<Box<M>>, String),
    /// `e{…}`
    Item(Box<M>, Box<M>),
    Let(Vec<(String, M)>, Box<M>),
    Each(Box<M>),
    /// An operator, `if`, or anything else that combines its parts.
    Mix(Vec<M>),
    /// `(a, b) => …`
    Func,
    Unread,
}

struct Parser<'s> {
    src: &'s str,
    toks: Vec<Token>,
    at: usize,
    depth: usize,
}

impl<'s> Parser<'s> {
    fn new(src: &'s str) -> Option<Self> {
        Some(Self {
            src,
            toks: lex(src)?,
            at: 0,
            depth: 0,
        })
    }

    fn op(&self, c: char) -> bool {
        matches!(self.toks.get(self.at), Some(t) if t.tok == Tok::Op(c))
    }

    fn eat(&mut self, c: char) -> bool {
        let hit = self.op(c);
        self.at += usize::from(hit);
        hit
    }

    fn word(&self, w: &str) -> bool {
        matches!(self.toks.get(self.at), Some(t) if t.tok == Tok::Name(w.into()))
    }

    fn eat_word(&mut self, w: &str) -> bool {
        let hit = self.word(w);
        self.at += usize::from(hit);
        hit
    }

    fn node(&self, from: usize, e: E) -> M {
        let first = self.toks.get(from);
        let last = self.toks.get(self.at.saturating_sub(1)).or(first);
        M {
            line: first.map_or(1, |t| t.line),
            end: last.map_or(1, |t| t.line),
            at: first.map_or(0, |t| t.from as u32),
            text: match (first, last) {
                (Some(a), Some(b)) if b.to >= a.from => shorten(&self.src[a.from..b.to]),
                _ => String::new(),
            },
            e,
        }
    }

    fn name(&mut self) -> Option<String> {
        let name = match &self.toks.get(self.at)?.tok {
            Tok::Name(n) | Tok::Quoted(n) => n.clone(),
            _ => return None,
        };
        self.at += 1;
        Some(name)
    }

    /// Skips to a `,`, `;`, `in` or closing bracket that belongs outside.
    fn skip(&mut self) {
        let mut depth = 0usize;
        while let Some(t) = self.toks.get(self.at) {
            match &t.tok {
                Tok::Op('(' | '[' | '{') => depth += 1,
                Tok::Op(')' | ']' | '}') if depth == 0 => return,
                Tok::Op(')' | ']' | '}') => depth -= 1,
                Tok::Op(',' | ';') if depth == 0 => return,
                Tok::Name(n) if n == "in" && depth == 0 => return,
                _ => {}
            }
            self.at += 1;
        }
    }

    fn expr(&mut self) -> M {
        let from = self.at;
        if self.depth >= MAX_DEPTH {
            self.skip();
            return self.node(from, E::Unread);
        }
        self.depth += 1;
        let out = self.expr_inner(from);
        self.depth -= 1;
        out
    }

    fn expr_inner(&mut self, from: usize) -> M {
        if self.eat_word("let") {
            let mut binds = Vec::new();
            while let Some(name) = self.name() {
                if !self.eat('=') {
                    break;
                }
                let value = self.expr();
                binds.push((name, value));
                if !self.eat(',') {
                    break;
                }
            }
            if self.eat_word("in") {
                let body = self.expr();
                return self.node(from, E::Let(binds, Box::new(body)));
            }
            self.skip();
            return self.node(from, E::Unread);
        }
        if self.eat_word("each") {
            let body = self.expr();
            return self.node(from, E::Each(Box::new(body)));
        }
        if self.eat_word("if") {
            let mut parts = vec![self.expr()];
            if self.eat_word("then") {
                parts.push(self.expr());
            }
            if self.eat_word("else") {
                parts.push(self.expr());
            }
            return self.node(from, E::Mix(parts));
        }
        if self.eat_word("try") {
            let mut parts = vec![self.expr()];
            if self.eat_word("otherwise") {
                parts.push(self.expr());
            }
            return self.node(from, E::Mix(parts));
        }
        if self.is_function() {
            // Parameters, `=>`, then a body that belongs to the function.
            while let Some(t) = self.toks.get(self.at) {
                self.at += 1;
                if t.tok == Tok::Op2("=>") {
                    break;
                }
            }
            self.expr();
            return self.node(from, E::Func);
        }
        let first = self.unary();
        // `"x" meta [...]` is x with notes about it.
        if self.eat_word("meta") {
            self.unary();
            return first;
        }
        let mut parts = vec![first];
        loop {
            let operator = match self.toks.get(self.at).map(|t| &t.tok) {
                Some(Tok::Op('+' | '-' | '*' | '/' | '&' | '=' | '<' | '>')) => true,
                Some(Tok::Op2("<>" | "<=" | ">=" | "??")) => true,
                Some(Tok::Name(n)) => matches!(n.as_str(), "and" | "or" | "is" | "as"),
                _ => false,
            };
            if !operator {
                break;
            }
            self.at += 1;
            // `x is nullable text`, `x as type …`
            self.eat_word("nullable");
            self.eat_word("type");
            parts.push(self.unary());
        }
        if parts.len() == 1 {
            return parts.remove(0);
        }
        self.node(from, E::Mix(parts))
    }

    /// `(a, optional b as text) as table =>`
    fn is_function(&self) -> bool {
        if !self.op('(') {
            return false;
        }
        let mut depth = 0usize;
        for (i, t) in self.toks[self.at..].iter().enumerate() {
            match &t.tok {
                Tok::Op('(') => depth += 1,
                Tok::Op(')') => {
                    depth -= 1;
                    if depth == 0 {
                        return self.toks[self.at + i + 1..]
                            .iter()
                            .take(4)
                            .take_while(|t| matches!(t.tok, Tok::Name(_) | Tok::Op2("=>")))
                            .any(|t| t.tok == Tok::Op2("=>"));
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn unary(&mut self) -> M {
        let from = self.at;
        let mut signed = false;
        while self.eat('-') || self.eat('+') || self.eat_word("not") {
            signed = true;
        }
        let e = self.postfix();
        if signed {
            return self.node(from, E::Mix(vec![e]));
        }
        e
    }

    fn postfix(&mut self) -> M {
        let from = self.at;
        let mut e = self.atom();
        let mut links = 0;
        loop {
            links += 1;
            if links > MAX_DEPTH {
                self.skip();
                return self.node(from, E::Unread);
            }
            if self.eat('(') {
                let args = self.list(')');
                e = self.node(from, E::Call(Box::new(e), args));
            } else if self.eat('{') {
                let key = self.expr();
                self.eat('}');
                self.eat('?');
                e = self.node(from, E::Item(Box::new(e), Box::new(key)));
            } else if self.op('[') {
                match self.field_name() {
                    Some(name) => {
                        self.eat('?');
                        e = self.node(from, E::Field(Some(Box::new(e)), name));
                    }
                    None => {
                        // Projection: `e[[a],[b]]`
                        self.at += 1;
                        self.skip_past(']');
                        e = self.node(from, E::Unread);
                    }
                }
            } else {
                return e;
            }
        }
    }

    fn skip_past(&mut self, close: char) {
        loop {
            self.skip();
            if self.at >= self.toks.len() || self.eat(close) {
                return;
            }
            self.at += 1;
        }
    }

    fn list(&mut self, close: char) -> Vec<M> {
        let mut out = Vec::new();
        while !self.eat(close) {
            if self.at >= self.toks.len() {
                break;
            }
            let before = self.at;
            out.push(self.expr());
            if self.at == before {
                self.at += 1;
            }
            // `{1..5}`
            if matches!(self.toks.get(self.at), Some(t) if t.tok == Tok::Op2("..")) {
                self.at += 1;
            }
            self.eat(',');
        }
        out
    }

    /// `[Name with spaces]`, not `[a = 1]`. Moves past it when it is one.
    fn field_name(&mut self) -> Option<String> {
        let open = self.toks.get(self.at)?;
        if open.tok != Tok::Op('[') {
            return None;
        }
        let mut i = self.at + 1;
        if let (Some(Tok::Quoted(n)), Some(Tok::Op(']'))) = (
            self.toks.get(i).map(|t| &t.tok),
            self.toks.get(i + 1).map(|t| &t.tok),
        ) {
            let n = n.clone();
            self.at = i + 2;
            return Some(n);
        }
        while let Some(t) = self.toks.get(i) {
            match &t.tok {
                Tok::Op(']') if i > self.at + 1 => {
                    let name = self.src[open.to..t.from].trim().to_string();
                    self.at = i + 1;
                    return Some(name);
                }
                Tok::Name(_) | Tok::Num(_) => i += 1,
                Tok::Op('.' | '-' | '/' | '%' | '$' | '#') => i += 1,
                _ => return None,
            }
        }
        None
    }

    fn atom(&mut self) -> M {
        let from = self.at;
        let Some(t) = self.toks.get(self.at).cloned() else {
            return self.node(from, E::Unread);
        };
        match t.tok {
            Tok::Op('(') => {
                self.at += 1;
                let e = self.expr();
                self.eat(')');
                e
            }
            Tok::Op('{') => {
                self.at += 1;
                let items = self.list('}');
                self.node(from, E::List(items))
            }
            Tok::Op('[') => {
                if let Some(name) = self.field_name() {
                    return self.node(from, E::Field(None, name));
                }
                self.at += 1;
                let mut fields = Vec::new();
                while !self.eat(']') {
                    if self.at >= self.toks.len() {
                        break;
                    }
                    // A field name may hold spaces.
                    let start = self.at;
                    while matches!(
                        self.toks.get(self.at).map(|t| &t.tok),
                        Some(Tok::Name(_) | Tok::Quoted(_) | Tok::Num(_))
                    ) {
                        self.at += 1;
                    }
                    let name = match (self.toks.get(start), self.at.checked_sub(start)) {
                        (
                            Some(Token {
                                tok: Tok::Quoted(n),
                                ..
                            }),
                            Some(1),
                        ) => n.clone(),
                        (Some(a), Some(n)) if n > 0 => {
                            self.src[a.from..self.toks[self.at - 1].to].to_string()
                        }
                        _ => String::new(),
                    };
                    if name.is_empty() || !self.eat('=') {
                        self.skip_past(']');
                        return self.node(from, E::Unread);
                    }
                    let value = self.expr();
                    fields.push((name, value));
                    self.eat(',');
                }
                self.node(from, E::Record(fields))
            }
            Tok::Str(s) => {
                self.at += 1;
                self.node(from, E::Str(s))
            }
            Tok::Num(_) => {
                self.at += 1;
                self.node(from, E::Lit)
            }
            Tok::Quoted(n) => {
                self.at += 1;
                self.node(from, E::Name(n))
            }
            Tok::Name(n) => {
                self.at += 1;
                match n.as_str() {
                    "null" | "true" | "false" => self.node(from, E::Lit),
                    // A type: `type text`, `type table [...]`.
                    "type" => {
                        self.eat_word("nullable");
                        self.eat_word("table");
                        if self.name().is_none() && (self.op('[') || self.op('{')) {
                            let close = if self.op('[') { ']' } else { '}' };
                            self.at += 1;
                            self.skip_past(close);
                        }
                        self.node(from, E::Lit)
                    }
                    _ => self.node(from, E::Name(n)),
                }
            }
            _ => self.node(from, E::Unread),
        }
    }
}

/// One `shared` query of a section document.
#[derive(Clone, Debug)]
struct Shared {
    name: String,
    attributes: Option<M>,
    value: M,
}

/// The members of a section document, and the first line of anything in it
/// that is not one.
fn section(src: &str) -> Option<(Vec<Shared>, Option<u32>)> {
    let mut p = Parser::new(src)?;
    let mut out = Vec::new();
    let mut lost = None;
    let mut attributes = None;
    while p.at < p.toks.len() {
        if p.op('[') {
            attributes = Some(p.atom());
            continue;
        }
        if p.eat_word("section") {
            p.skip();
            p.eat(';');
            attributes = None;
            continue;
        }
        p.eat_word("shared");
        let before = p.at;
        let line = p.toks.get(before).map(|t| t.line);
        if let Some(name) = p.name()
            && p.eat('=')
        {
            let value = p.expr();
            out.push(Shared {
                name,
                attributes: attributes.take(),
                value,
            });
        } else if !p.op(';') {
            lost = lost.or(line);
        }
        p.skip();
        if !p.eat(';') && p.at == before {
            p.at += 1;
        }
    }
    Some((out, lost))
}

// ---- values --------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Val {
    Table(T),
    /// Somewhere inside a Fabric workspace or item, on the way to a table.
    Nav(Nav),
    Str(String),
    List(Vec<M>),
    Record(Vec<(String, M)>),
    Plain,
}

#[derive(Clone, Debug, PartialEq)]
enum Nav {
    /// The list of workspaces a Fabric connector shows.
    Root,
    Workspace(String),
    Place(Place),
    /// One schema of an item.
    Schema(Place, String),
}

/// A table and the nested tables a join left in it.
#[derive(Clone, Debug, Default, PartialEq)]
struct T {
    rel: Relation,
    nested: BTreeMap<String, Relation>,
}

impl T {
    fn of(rel: Relation) -> Val {
        Val::Table(T {
            rel,
            nested: BTreeMap::new(),
        })
    }
}

#[derive(Clone)]
enum Query<'q> {
    Text(&'q M),
    /// Already read into the graph.
    Dataset(DatasetId),
    /// A shared expression, which stands in a file of its own.
    Elsewhere(&'q Shelf),
}

struct Eval<'a, 'q> {
    b: &'a mut Builder,
    workspace_id: String,
    process: ProcessId,
    routines: &'a Routines,
    queries: HashMap<String, Query<'q>>,
    /// The code that uses the shared expression being read, and where: it
    /// fails when the expression does.
    outer: Option<(ProcessId, u32)>,
    /// Lines before the text being read.
    line_base: u32,
    depth: usize,
    /// Expressions evaluated so far; a query that refers back over and over
    /// must not multiply.
    steps: usize,
    /// Names resolved so far in the step being read.
    nth: u32,
}

type Env<'e> = Vec<(&'e [(String, M)], usize)>;

const MAX_STEPS: usize = 20_000;

impl<'q> Eval<'_, 'q> {
    fn line(&self, m: &M) -> u32 {
        self.line_base + m.line
    }

    fn lost(&self, m: &M, from: &[&Relation]) -> Val {
        let mut gap = Gap::new(UnknownReason::NotFollowed, m.text.clone(), self.line(m));
        for r in from {
            gap.over(r);
        }
        let mut rel = Relation {
            opaque: Some(gap),
            ..Relation::default()
        };
        for r in from {
            rel.absorb_rows_from(&r.rows, &r.row_gaps);
        }
        T::of(rel)
    }

    fn eval(&mut self, m: &M, env: &Env<'_>) -> Val {
        self.steps += 1;
        if self.depth >= MAX_STEPS_DEEP || self.steps > MAX_STEPS {
            return T::of(Relation::opaque(
                UnknownReason::Limit,
                m.text.clone(),
                self.line(m),
            ));
        }
        self.depth += 1;
        let nth = std::mem::take(&mut self.nth);
        let out = self.eval_inner(m, env);
        self.nth = nth;
        self.depth -= 1;
        out
    }

    fn eval_inner(&mut self, m: &M, env: &Env<'_>) -> Val {
        match &m.e {
            E::Str(s) => Val::Str(s.clone()),
            E::Lit => Val::Plain,
            E::List(items) => Val::List(items.clone()),
            E::Record(fields) => Val::Record(fields.clone()),
            E::Let(binds, body) => {
                for (name, value) in binds {
                    self.step_name(name, value);
                }
                let mut inner = env.clone();
                inner.push((binds, binds.len()));
                self.eval(body, &inner)
            }
            E::Name(n) => {
                self.step_name(n, m);
                self.name(n, m, env)
            }
            E::Item(base, key) => {
                let base = self.eval(base, env);
                let out = self.navigate(base, key, m, env);
                if let Val::Table(T {
                    rel: Relation { base: Some(id), .. },
                    ..
                }) = &out
                {
                    let line = self.line(m);
                    self.b.touch(self.process, *id, line);
                    let name = self.b.graph.datasets[*id as usize].name.clone();
                    self.own(&name, m);
                }
                out
            }
            // `{…}[Data]` was already followed by the item step.
            E::Field(Some(base), name) => match self.eval(base, env) {
                v @ (Val::Nav(_) | Val::Table(_)) if name == "Data" || name == "Content" => v,
                Val::Record(fields) => match fields.iter().find(|(n, _)| n == name) {
                    Some((_, v)) => self.eval(v, env),
                    None => self.lost(m, &[]),
                },
                Val::Table(t) => self.lost(m, &[&t.rel]),
                _ => self.lost(m, &[]),
            },
            E::Call(f, args) => match &f.e {
                E::Name(name) => self.call(name, args, m, env),
                _ => self.lost(m, &[]),
            },
            E::Mix(parts) => {
                // Text built from known text.
                let texts: Option<Vec<String>> = parts
                    .iter()
                    .map(|p| match self.eval(p, env) {
                        Val::Str(s) => Some(s),
                        _ => None,
                    })
                    .collect();
                match texts {
                    Some(t) if m.text.contains('&') => Val::Str(t.concat()),
                    _ => self.lost(m, &[]),
                }
            }
            _ => self.lost(m, &[]),
        }
    }

    fn name(&mut self, n: &str, m: &M, env: &Env<'_>) -> Val {
        // Innermost `let` first; a binding may only see what M lets it see,
        // so a step that names itself is not followed for ever.
        for (i, (binds, visible)) in env.iter().enumerate().rev() {
            if let Some(at) = binds[..*visible].iter().rposition(|(name, _)| name == n) {
                let mut inner: Env<'_> = env[..i].to_vec();
                inner.push((binds, at));
                return self.eval(&binds[at].1, &inner);
            }
        }
        match self.queries.get(&n.to_lowercase()).cloned() {
            Some(Query::Dataset(id)) => T::of(Relation::table(self.b, id)),
            Some(Query::Elsewhere(s)) => {
                let here = self.line(m);
                let outer = self.outer.or(Some((self.process, here)));
                let outer = std::mem::replace(&mut self.outer, outer);
                let process = std::mem::replace(&mut self.process, s.process);
                let base = std::mem::replace(&mut self.line_base, s.line_base);
                let extent = std::mem::replace(&mut self.b.extent, s.extent);
                let out = self.eval(&s.value, &Vec::new());
                self.b.extent = extent;
                self.line_base = base;
                self.process = process;
                self.outer = outer;
                out
            }
            Some(Query::Text(q)) => {
                let base = std::mem::take(&mut self.line_base);
                let out = self.eval(q, &Vec::new());
                self.line_base = base;
                out
            }
            None => self.lost(m, &[]),
        }
    }

    fn text(&mut self, m: &M, env: &Env<'_>) -> Option<String> {
        match self.eval(m, env) {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }

    /// `{"a", "b"}` or `"a"`.
    fn texts(&mut self, m: &M, env: &Env<'_>) -> Option<Vec<String>> {
        match self.eval(m, env) {
            Val::Str(s) => Some(vec![s]),
            Val::List(items) => items.iter().map(|i| self.text(i, env)).collect(),
            _ => None,
        }
    }

    /// `{{"a", …}, …}` or one `{"a", …}` pair: the inner lists.
    fn rows_of(&mut self, m: &M, env: &Env<'_>) -> Option<Vec<Vec<M>>> {
        let Val::List(items) = self.eval(m, env) else {
            return None;
        };
        if items.is_empty() {
            return Some(Vec::new());
        }
        if !matches!(self.eval(&items[0], env), Val::List(_)) {
            return Some(vec![items]);
        }
        items
            .iter()
            .map(|i| match self.eval(i, env) {
                Val::List(l) => Some(l),
                Val::Str(_) => Some(vec![i.clone()]),
                _ => None,
            })
            .collect()
    }

    fn navigate(&mut self, base: Val, key: &M, m: &M, env: &Env<'_>) -> Val {
        let nav = match base {
            Val::Nav(n) => n,
            Val::Table(t) => return self.lost(m, &[&t.rel]),
            _ => return self.lost(m, &[]),
        };
        let Val::Record(fields) = self.eval(key, env) else {
            return self.lost(m, &[]);
        };
        let mut get = |name: &str| {
            let v = fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(name));
            v.and_then(|(_, v)| self.text(v, env))
        };
        let workspace = get("workspaceId");
        let item = get("lakehouseId")
            .or_else(|| get("warehouseId"))
            .or_else(|| get("dataflowId"))
            .or_else(|| get("databaseId"));
        let schema = get("Schema");
        let table = get("Item").or_else(|| get("entity"));
        let id = get("Id").or_else(|| get("Name"));
        let kind = get("ItemKind").or_else(|| get("Kind")).unwrap_or_default();
        match nav {
            Nav::Root | Nav::Workspace(_) => {
                if let Some(ws) = workspace {
                    return Val::Nav(Nav::Workspace(ws));
                }
                if let Some(id) = item {
                    let place = match self.b.item_by_id(&id) {
                        Some(k) => Place::Item(k),
                        None => Place::External(format!("Fabric item {id}")),
                    };
                    return Val::Nav(Nav::Place(place));
                }
                // The connector's own folder level.
                if matches!(id.as_deref(), Some("Workspaces" | "Environments")) {
                    return Val::Nav(nav);
                }
                self.lost(m, &[])
            }
            Nav::Place(place) => {
                let own = if self.is_dataflow(&place) { "" } else { "dbo" };
                match (schema, table, id) {
                    (schema, Some(t), _) => {
                        self.stored(place, schema.as_deref().unwrap_or(own), &t)
                    }
                    (Some(s), None, None) => Val::Nav(Nav::Schema(place, s)),
                    (_, None, Some(id)) if kind.eq_ignore_ascii_case("schema") => {
                        Val::Nav(Nav::Schema(place, id))
                    }
                    (_, None, Some(id)) if kind.eq_ignore_ascii_case("table") => {
                        match id.split_once('.') {
                            Some((s, t)) => self.stored(place, s, t),
                            None => self.stored(place, own, &id),
                        }
                    }
                    // `Sql.Databases(host){[Name="db"]}`
                    (_, None, Some(db)) => match place {
                        Place::External(host) => {
                            let place = self.database(&host, &db);
                            Val::Nav(Nav::Place(place))
                        }
                        Place::Item(_) => self.lost(m, &[]),
                    },
                    _ => self.lost(m, &[]),
                }
            }
            Nav::Schema(place, s) => match table.or(id) {
                Some(t) => self.stored(place, &s, &t),
                None => self.lost(m, &[]),
            },
        }
    }

    fn is_dataflow(&self, place: &Place) -> bool {
        matches!(place, Place::Item(k)
            if self.b.item_type(k) == Some(&crate::model::ItemType::Dataflow))
    }

    fn stored(&mut self, place: Place, schema: &str, table: &str) -> Val {
        let id = self.b.dataset(place, schema, table, DatasetKind::Table);
        T::of(Relation::table(self.b, id))
    }

    /// `Sql.Database(host, db)`: Fabric answers to an item ID or, on its own
    /// hosts, to an item name.
    fn database(&self, host: &str, db: &str) -> Place {
        let fabric = host.to_lowercase().contains(".fabric.");
        self.b
            .item_by_id(db)
            .or_else(|| {
                fabric
                    .then(|| self.b.store_by_name(&self.workspace_id, db))
                    .flatten()
            })
            .map_or_else(|| Place::External(format!("{host}/{db}")), Place::Item)
    }

    fn native(&mut self, place: &Place, sql: &str, m: &M) -> Val {
        let line = self.line(m);
        match place {
            Place::Item(store) => {
                // The query's own lines may be `#(lf)` in one line here.
                let extent = self.b.extent;
                self.b.extent = self.span(m);
                let mut r = SqlReader::new(self.b, tsql_home(store), self.process, self.routines);
                r.line_base = line.saturating_sub(1);
                let rel = r.read_query(sql);
                self.b.extent = extent;
                T::of(rel)
            }
            Place::External(_) => T::of(Relation::opaque(UnknownReason::OutsideSource, sql, line)),
        }
    }

    /// `Table.Pivot(t, {"a", "b"}, "ssn", "amount")` names columns after
    /// values.
    fn note_pivot(&mut self, args: &[M], m: &M) {
        let Some(E::List(values)) = args.get(1).map(|a| &a.e) else {
            return;
        };
        let text = |m: &M| match &m.e {
            E::Str(s) => Some(s.clone()),
            _ => None,
        };
        let pivot = Pivot {
            process: self.process,
            line: self.line(m),
            by: args.get(2).and_then(text).unwrap_or_default(),
            of: Vec::new(),
            unsure: true,
            names: values.iter().filter_map(text).collect(),
        };
        self.b.pivot(pivot);
    }

    fn call(&mut self, name: &str, args: &[M], m: &M, env: &Env<'_>) -> Val {
        if name == "Table.Pivot" {
            self.note_pivot(args, m);
        }
        match name {
            "Lakehouse.Contents"
            | "Fabric.Warehouse"
            | "PowerPlatform.Dataflows"
            | "PowerBI.Dataflows"
            | "Fabric.SqlDatabase" => return Val::Nav(Nav::Root),
            "Sql.Database" => {
                let host = args.first().and_then(|a| self.text(a, env));
                let db = args.get(1).and_then(|a| self.text(a, env));
                let (Some(host), Some(db)) = (host, db) else {
                    let line = self.line(m);
                    return T::of(Relation::opaque(
                        UnknownReason::Dynamic,
                        m.text.clone(),
                        line,
                    ));
                };
                let place = self.database(&host, &db);
                if let Some(options) = args.get(2)
                    && let Val::Record(fields) = self.eval(options, env)
                    && let Some((_, q)) = fields.iter().find(|(n, _)| n == "Query")
                {
                    return match self.text(q, env) {
                        Some(sql) => self.native(&place, &sql, m),
                        None => T::of(Relation::opaque(
                            UnknownReason::Dynamic,
                            q.text.clone(),
                            self.line(q),
                        )),
                    };
                }
                return Val::Nav(Nav::Place(place));
            }
            "Sql.Databases" => {
                return match args.first().and_then(|a| self.text(a, env)) {
                    Some(host) => Val::Nav(Nav::Place(Place::External(host))),
                    None => self.lost(m, &[]),
                };
            }
            "Value.NativeQuery" => {
                let base = args.first().map(|a| self.eval(a, env));
                let sql = args.get(1).and_then(|a| self.text(a, env));
                return match (base, sql) {
                    (Some(Val::Nav(Nav::Place(p))), Some(sql)) => self.native(&p, &sql, m),
                    (_, None) => T::of(Relation::opaque(
                        UnknownReason::Dynamic,
                        m.text.clone(),
                        self.line(m),
                    )),
                    _ => self.lost(m, &[]),
                };
            }
            _ => {}
        }
        if name == "Table.Combine" {
            let Some(Val::List(items)) = args.first().map(|a| self.eval(a, env)) else {
                return self.lost(m, &[]);
            };
            let mut all: Option<Relation> = None;
            for i in &items {
                let Val::Table(t) = self.eval(i, env) else {
                    return self.lost(m, &[]);
                };
                all = Some(match all {
                    None => t.rel,
                    Some(r) => r.union_by_name(self.b, t.rel, false),
                });
            }
            return T::of(all.unwrap_or_default());
        }
        // Everything else follows only as a step on a table.
        let first = args.first().map(|a| self.eval(a, env));
        let Some(Val::Table(t)) = first else {
            return self.lost(m, &[]);
        };
        self.table_step(name, t, args, m, env)
    }

    /// The lines of a step, or all that is known of where it stands.
    fn span(&self, m: &M) -> Option<Extent> {
        match self.b.extent {
            Some(e) if !e.exact => Some(e),
            _ => self.b.piece(
                self.process,
                self.line(m),
                self.line_base + m.end.max(m.line),
            ),
        }
    }

    /// Where the next name of step `m` is used. Reading the step again gives
    /// the same places.
    fn site(&mut self, m: &M) -> UseSite {
        self.nth += 1;
        UseSite {
            process: self.process,
            line: self.line(m),
            site: Site::Id((m.at << 8) | self.nth.min(255)),
            record: true,
        }
    }

    fn column(&mut self, rel: &Relation, name: &str, m: &M) -> Field {
        let site = self.site(m);
        let span = self.span(m);
        let found = self.b.within(span, |b| find_in(b, rel, name, site));
        if let (Lookup::One(f), Some((process, line))) = (&found, self.outer) {
            for n in f.origins.keys() {
                self.b.column_use(*n, process, line, false);
            }
        }
        resolved(found, name, site.line)
    }

    /// A step called like the column or table is neither.
    fn step_name(&mut self, name: &str, m: &M) {
        let (process, line, span) = (self.process, self.line(m), self.span(m));
        self.b
            .within(span, |b| b.saw(process, name, line, Site::Id(m.at << 8)));
    }

    /// `name` is written in `m` for something it makes itself.
    fn own(&mut self, name: &str, m: &M) {
        let site = self.site(m);
        let span = self.span(m);
        self.b
            .within(span, |b| b.saw(site.process, name, site.line, site.site));
    }

    /// Every `[Column]` an `each` reads, as one value.
    fn row_expr(&mut self, rel: &Relation, m: &M, usage: Usage) -> Field {
        let mut names = Vec::new();
        let mut unread = Vec::new();
        row_fields(m, &mut names, &mut unread, 0);
        let mut out = Field {
            text: m.text.clone(),
            ..Field::default()
        };
        for n in names {
            let f = self.column(rel, &n, m);
            out.absorb(&f, usage);
        }
        for text in unread {
            let mut gap = Gap::new(UnknownReason::NotFollowed, text, self.line(m));
            gap.over(rel);
            out.gaps.insert(gap);
        }
        out
    }

    fn table_step(&mut self, name: &str, mut t: T, args: &[M], m: &M, env: &Env<'_>) -> Val {
        let before = t.rel.clone();
        macro_rules! or_lost {
            ($e:expr) => {
                match $e {
                    Some(v) => v,
                    None => return self.lost(m, &[&before]),
                }
            };
        }
        let arg = |i: usize| args.get(i);
        match name {
            "Table.Buffer"
            | "Table.StopFolding"
            | "Table.FirstN"
            | "Table.LastN"
            | "Table.Range"
            | "Table.Skip"
            | "Table.RemoveFirstN"
            | "Table.RemoveLastN"
            | "Table.RemoveRowsWithErrors"
            | "Table.ReverseRows"
            | "Table.Repeat"
            | "Value.ReplaceType"
            | "Table.AlternateRows" => Val::Table(t),
            // These name columns and pass them on: without one they fail.
            "Table.ReorderColumns" | "Table.FillDown" | "Table.FillUp" | "Table.AddKey" => {
                for n in or_lost!(arg(1).and_then(|a| self.texts(a, env))) {
                    self.column(&before, &n, m);
                }
                Val::Table(t)
            }
            "Table.ReplaceValue" => {
                let mut with = Field::default();
                for a in [arg(1), arg(2)].into_iter().flatten() {
                    if let E::Each(body) = &a.e {
                        let read = self.row_expr(&before, body, Usage::Transformation);
                        with.absorb(&read, Usage::Transformation);
                    }
                }
                for n in or_lost!(arg(4).and_then(|a| self.texts(a, env))) {
                    let mut f = self.column(&before, &n, m);
                    f.name = n;
                    f.absorb(&with, Usage::Transformation);
                    t.rel.set(f);
                }
                Val::Table(t)
            }
            "Table.TransformColumnTypes" | "Table.ReplaceErrorValues" => {
                // Names a column: dropping it makes this step fail.
                for row in or_lost!(arg(1).and_then(|a| self.rows_of(a, env))) {
                    let n = or_lost!(row.first().and_then(|n| self.text(n, env)));
                    self.column(&before, &n, m);
                }
                Val::Table(t)
            }
            "Table.SelectColumns" => {
                let names = or_lost!(arg(1).and_then(|a| self.texts(a, env)));
                let mut rel = Relation::default();
                rel.absorb_rows_from(&before.rows, &before.row_gaps);
                for n in &names {
                    let mut f = self.column(&before, n, m);
                    f.name.clone_from(n);
                    rel.fields.push(f);
                }
                t.nested.retain(|k, _| names.contains(k));
                t.rel = rel;
                Val::Table(t)
            }
            "Table.RemoveColumns" => {
                for n in or_lost!(arg(1).and_then(|a| self.texts(a, env))) {
                    if t.nested.remove(&n).is_none() {
                        self.column(&before, &n, m);
                    }
                    t.rel.remove(&n);
                }
                Val::Table(t)
            }
            "Table.RenameColumns" => {
                let rows = or_lost!(arg(1).and_then(|a| self.rows_of(a, env)));
                let mut renamed = Vec::new();
                for row in rows {
                    let names: Option<Vec<String>> =
                        row.iter().map(|n| self.text(n, env)).collect();
                    let names = or_lost!(names);
                    let [from, to] = names.as_slice() else {
                        return self.lost(m, &[&before]);
                    };
                    if let Some(inner) = t.nested.remove(from) {
                        t.nested.insert(to.clone(), inner);
                        continue;
                    }
                    let mut f = self.column(&before, from, m);
                    self.own(to, m);
                    f.name.clone_from(to);
                    t.rel.remove(from);
                    renamed.push(f);
                }
                for f in renamed {
                    t.rel.set(f);
                }
                Val::Table(t)
            }
            "Table.DuplicateColumn" => {
                let from = or_lost!(arg(1).and_then(|a| self.text(a, env)));
                let to = or_lost!(arg(2).and_then(|a| self.text(a, env)));
                let mut f = self.column(&before, &from, m);
                self.own(&to, m);
                f.name = to;
                t.rel.set(f);
                Val::Table(t)
            }
            "Table.AddColumn" => {
                let to = or_lost!(arg(1).and_then(|a| self.text(a, env)));
                let mut f = match arg(2).map(|a| (&a.e, a)) {
                    Some((E::Each(body), _)) => self.row_expr(&before, body, Usage::Transformation),
                    _ => {
                        let mut gap =
                            Gap::new(UnknownReason::NotFollowed, m.text.clone(), self.line(m));
                        gap.over(&before);
                        Field {
                            gaps: BTreeSet::from([gap]),
                            ..Field::default()
                        }
                    }
                };
                self.own(&to, m);
                f.name = to;
                t.rel.set(f);
                Val::Table(t)
            }
            "Table.AddIndexColumn" => {
                let to = or_lost!(arg(1).and_then(|a| self.text(a, env)));
                self.own(&to, m);
                t.rel.set(Field::named(to));
                Val::Table(t)
            }
            "Table.TransformColumns" => {
                for row in or_lost!(arg(1).and_then(|a| self.rows_of(a, env))) {
                    let n = or_lost!(row.first().and_then(|n| self.text(n, env)));
                    let found = self.column(&before, &n, m);
                    let mut f = Field::named(n);
                    f.absorb(&found, Usage::Transformation);
                    f.text = row.get(1).map(|e| e.text.clone()).unwrap_or_default();
                    t.rel.set(f);
                }
                Val::Table(t)
            }
            "Table.CombineColumns" => {
                let from = or_lost!(arg(1).and_then(|a| self.texts(a, env)));
                let to = or_lost!(arg(3).and_then(|a| self.text(a, env)));
                self.own(&to, m);
                let mut f = Field::named(to);
                for n in &from {
                    let found = self.column(&before, n, m);
                    f.absorb(&found, Usage::Transformation);
                }
                f.text.clone_from(&m.text);
                for n in &from {
                    t.rel.remove(n);
                }
                t.rel.set(f);
                Val::Table(t)
            }
            "Table.SelectRows" => {
                let f = match arg(1).map(|a| &a.e) {
                    Some(E::Each(body)) => self.row_expr(&before, body, Usage::Filter),
                    _ => return self.lost(m, &[&before]),
                };
                t.rel.influence(&f, Usage::Filter);
                Val::Table(t)
            }
            "Table.Distinct" => {
                if let Some(keys) = arg(1).and_then(|a| self.texts(a, env)) {
                    for n in keys {
                        let f = self.column(&before, &n, m);
                        t.rel.influence(&f, Usage::Filter);
                    }
                } else {
                    let site = self.site(m);
                    let f = whole(self.b, &before, site);
                    t.rel.influence(&f, Usage::Filter);
                }
                Val::Table(t)
            }
            "Table.Sort" => {
                for row in or_lost!(arg(1).and_then(|a| self.rows_of(a, env))) {
                    let n = or_lost!(row.first().and_then(|n| self.text(n, env)));
                    let f = self.column(&before, &n, m);
                    t.rel.influence(&f, Usage::Sort);
                }
                Val::Table(t)
            }
            "Table.Group" => {
                let keys = or_lost!(arg(1).and_then(|a| self.texts(a, env)));
                let mut rel = Relation::default();
                rel.absorb_rows_from(&before.rows, &before.row_gaps);
                for n in keys {
                    let mut f = self.column(&before, &n, m);
                    rel.influence(&f, Usage::GroupBy);
                    f.name = n;
                    rel.fields.push(f);
                }
                for row in or_lost!(arg(2).and_then(|a| self.rows_of(a, env))) {
                    let n = or_lost!(row.first().and_then(|n| self.text(n, env)));
                    let mut f = match row.get(1).map(|e| &e.e) {
                        Some(E::Each(body)) => self.row_expr(&before, body, Usage::Aggregation),
                        _ => return self.lost(m, &[&before]),
                    };
                    self.own(&n, m);
                    f.name = n;
                    rel.fields.push(f);
                }
                T::of(rel)
            }
            "Table.NestedJoin" | "Table.Join" => {
                let left = or_lost!(arg(1).and_then(|a| self.texts(a, env)));
                let Some(Val::Table(other)) = arg(2).map(|a| self.eval(a, env)) else {
                    return self.lost(m, &[&before]);
                };
                let right = or_lost!(arg(3).and_then(|a| self.texts(a, env)));
                for n in &left {
                    let f = self.column(&before, n, m);
                    t.rel.influence(&f, Usage::Join);
                }
                for n in &right {
                    let f = self.column(&other.rel, n, m);
                    t.rel.influence(&f, Usage::Join);
                }
                if name == "Table.Join" {
                    t.rel = t.rel.beside(other.rel);
                    return Val::Table(t);
                }
                t.rel.absorb_rows_from(&other.rel.rows, &other.rel.row_gaps);
                let to = or_lost!(arg(4).and_then(|a| self.text(a, env)));
                self.own(&to, m);
                t.rel.remove(&to);
                t.nested.insert(to, other.rel);
                Val::Table(t)
            }
            "Table.ExpandTableColumn" => {
                let from = or_lost!(arg(1).and_then(|a| self.text(a, env)));
                let names = or_lost!(arg(2).and_then(|a| self.texts(a, env)));
                let to = match arg(3) {
                    Some(a) => or_lost!(self.texts(a, env)),
                    None => names.clone(),
                };
                let inner = or_lost!(t.nested.remove(&from));
                if to.len() != names.len() {
                    return self.lost(m, &[&before]);
                }
                for (n, to) in names.iter().zip(to) {
                    let mut f = self.column(&inner, n, m);
                    self.own(&to, m);
                    f.name = to;
                    t.rel.set(f);
                }
                Val::Table(t)
            }
            _ => self.lost(m, &[&before]),
        }
    }
}

/// `[Column]` and `_[Column]` reads of the current row. A nested `each` has
/// its own row, so its fields are only taken where it runs over a column's
/// list (`List.Transform([x], each _ + 1)`), which has none.
fn row_fields(m: &M, names: &mut Vec<String>, unread: &mut Vec<String>, depth: usize) {
    if depth > MAX_DEPTH {
        unread.push(m.text.clone());
        return;
    }
    let mut go = |m: &M| row_fields(m, names, unread, depth + 1);
    match &m.e {
        E::Field(None, n) => names.push(n.clone()),
        E::Field(Some(base), n) => match &base.e {
            E::Name(row) if row == "_" => names.push(n.clone()),
            _ => go(base),
        },
        E::Call(f, args) => {
            // `Record.Field(_, x)` picks a column while it runs.
            let whole_row = args.iter().any(|a| a.e == E::Name("_".into()));
            if whole_row && !m.text.starts_with("Table.RowCount") {
                unread.push(m.text.clone());
                return;
            }
            if !matches!(f.e, E::Name(_)) {
                go(f);
            }
            args.iter().for_each(go);
        }
        E::Item(a, b) => {
            go(a);
            go(b);
        }
        E::List(items) | E::Mix(items) => items.iter().for_each(go),
        E::Record(fields) => fields.iter().for_each(|(_, v)| go(v)),
        E::Let(binds, body) => {
            binds.iter().for_each(|(_, v)| go(v));
            go(body);
        }
        E::Unread => unread.push(m.text.clone()),
        E::Each(_) | E::Func | E::Name(_) | E::Str(_) | E::Lit => {}
    }
}

/// Names a query refers to, for reading order.
fn refers(m: &M, out: &mut BTreeSet<String>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    let mut go = |m: &M| refers(m, out, depth + 1);
    match &m.e {
        E::Name(n) => {
            out.insert(n.to_lowercase());
        }
        E::Call(f, args) => {
            go(f);
            args.iter().for_each(go);
        }
        E::Item(a, b) => {
            go(a);
            go(b);
        }
        E::List(items) | E::Mix(items) => items.iter().for_each(go),
        E::Record(fields) => fields.iter().for_each(|(_, v)| go(v)),
        E::Let(binds, body) => {
            binds.iter().for_each(|(_, v)| go(v));
            go(body);
        }
        E::Field(Some(b), _) | E::Each(b) => go(b),
        _ => {}
    }
}

// ---- Dataflow Gen2 -------------------------------------------------------

pub fn read_dataflow(
    b: &mut Builder,
    key: &ResourceKey,
    def: &DecodedDefinition,
    routines: &Routines,
) {
    for part in &def.parts {
        let Some(text) = part.text.as_deref().filter(|_| part.path.ends_with(".pq")) else {
            continue;
        };
        let process = |b: &mut Builder, name: &str, line: u32, defines| {
            b.process(Process {
                item: Some(key.clone()),
                kind: ProcessKind::Dataflow,
                name: name.to_string(),
                path: part.path.clone(),
                line,
                defines,
            })
        };
        let parsed = section(text);
        if let Some(line) = parsed.as_ref().map_or(Some(1), |(_, lost)| *lost) {
            let p = process(b, &part.path, line, None);
            let gap = Gap::new(UnknownReason::NotParsed, part.path.clone(), line);
            b.gap(p, &gap, text);
        }
        let Some((queries, _)) = parsed else {
            continue;
        };
        let index: HashMap<String, usize> = queries
            .iter()
            .enumerate()
            .map(|(i, q)| (q.name.to_lowercase(), i))
            .collect();
        let reads: Vec<Vec<usize>> = queries
            .iter()
            .map(|q| {
                let mut names = BTreeSet::new();
                refers(&q.value, &mut names, 0);
                names.iter().filter_map(|n| index.get(n).copied()).collect()
            })
            .collect();
        let mut known: HashMap<String, Query<'_>> = queries
            .iter()
            .map(|q| (q.name.to_lowercase(), Query::Text(&q.value)))
            .collect();
        for i in read_order(&reads) {
            let q = &queries[i];
            if q.name.ends_with("_DataDestination") || matches!(q.value.e, E::Func | E::Str(_)) {
                continue;
            }
            let line = q.value.line;
            let p = process(b, &q.name, line, None);
            let mut eval = Eval {
                b,
                workspace_id: key.workspace_id.clone(),
                process: p,
                routines,
                queries: known.clone(),
                outer: None,
                line_base: 0,
                depth: 0,
                steps: 0,
                nth: 0,
            };
            let Val::Table(t) = eval.eval(&q.value, &Vec::new()) else {
                continue;
            };
            let id = b.dataset(Place::Item(key.clone()), "", &q.name, DatasetKind::View);
            b.graph.processes[p as usize].defines = Some(id);
            let w = Write {
                target: id,
                process: p,
                evidence: Evidence::Parsed,
                line,
            };
            b.write_by_name(w, &t.rel);
            if t.rel.closed() && t.nested.is_empty() {
                let names: Vec<String> = t.rel.fields.iter().map(|f| f.name.clone()).collect();
                b.set_known(id, &names);
            }
            known.insert(q.name.to_lowercase(), Query::Dataset(id));
            if let Some(attributes) = &q.attributes {
                // A load is a job of its own: when it fails the query is
                // still there.
                let load = process(b, &q.name, line, None);
                destinations(b, key, attributes, id, load, routines, &known);
            }
        }
    }
}

fn record<'m>(m: &'m M, name: &str) -> Option<&'m M> {
    match &m.e {
        E::Record(fields) => fields.iter().find(|(n, _)| n == name).map(|(_, v)| v),
        _ => None,
    }
}

fn literal(m: Option<&M>) -> Option<&str> {
    match m.map(|m| &m.e) {
        Some(E::Str(s)) => Some(s),
        _ => None,
    }
}

fn destinations(
    b: &mut Builder,
    key: &ResourceKey,
    attributes: &M,
    query: DatasetId,
    process: ProcessId,
    routines: &Routines,
    queries: &HashMap<String, Query<'_>>,
) {
    let Some(list) = record(attributes, "DataDestinations") else {
        return;
    };
    let E::List(list) = &list.e else { return };
    for d in list {
        let target = record(d, "Definition")
            .and_then(|def| literal(record(def, "QueryName")))
            .map(str::to_lowercase);
        let Some(Query::Text(place)) = target.and_then(|t| queries.get(&t)) else {
            let gap = Gap::new(UnknownReason::NotFollowed, d.text.clone(), d.line);
            b.gap(process, &gap, "");
            continue;
        };
        let mut eval = Eval {
            b,
            workspace_id: key.workspace_id.clone(),
            process,
            routines,
            queries: queries.clone(),
            outer: None,
            line_base: 0,
            depth: 0,
            steps: 0,
            nth: 0,
        };
        let base = match eval.eval(place, &Vec::new()) {
            Val::Table(T {
                rel: Relation { base: Some(id), .. },
                ..
            }) => id,
            _ => {
                let mut gap = Gap::new(UnknownReason::NotFollowed, place.text.clone(), d.line);
                gap.tables = vec![query];
                b.gap(process, &gap, "");
                continue;
            }
        };
        let source = Relation::table(b, query);
        let mappings = record(d, "Settings")
            .and_then(|s| record(s, "ColumnSettings"))
            .and_then(|s| record(s, "Mappings"))
            .and_then(|m| match &m.e {
                E::List(l) if !l.is_empty() => Some(l),
                _ => None,
            });
        let w = |evidence| Write {
            target: base,
            process,
            evidence,
            line: d.line,
        };
        match mappings {
            Some(list) => {
                for pair in list {
                    let from = literal(record(pair, "SourceColumnName"));
                    let to = literal(record(pair, "DestinationColumnName"));
                    let (Some(from), Some(to)) = (from, to) else {
                        let gap =
                            Gap::new(UnknownReason::NotFollowed, pair.text.clone(), pair.line);
                        b.gap(process, &gap, "");
                        continue;
                    };
                    let site = UseSite {
                        process,
                        line: pair.line,
                        site: Site::Next,
                        record: true,
                    };
                    let place = b.piece(
                        process,
                        pair.line,
                        pair.line + pair.text.matches('\n').count() as u32,
                    );
                    b.within(place, |b| {
                        let f = resolved(find_in(b, &source, from, site), from, pair.line);
                        b.write_field(w(Evidence::Declared), to, &f);
                        // The load names the column it fills: without it the
                        // load fails.
                        let filled = b.column(base, to);
                        b.column_use(filled, process, pair.line, false);
                        b.saw(process, to, pair.line, Site::Next);
                    });
                }
            }
            // Managed settings: the destination takes the query's columns.
            None => {
                let automatic = record(d, "Settings")
                    .and_then(|s| literal(record(s, "Kind")))
                    .is_some_and(|k| k == "Automatic");
                let evidence = if automatic {
                    Evidence::Declared
                } else {
                    Evidence::NameMatch
                };
                b.write_by_name(w(evidence), &source);
            }
        }
    }
}

// ---- semantic models -----------------------------------------------------

/// One shared expression of a semantic model, parsed once.
pub struct Shelf {
    name: String,
    value: M,
    process: ProcessId,
    line_base: u32,
    extent: Option<Extent>,
}

#[derive(Default)]
pub struct Expressions {
    parsed: Vec<Shelf>,
}

impl Expressions {
    pub fn add(
        &mut self,
        name: &str,
        text: &str,
        process: ProcessId,
        line_base: u32,
        extent: Option<Extent>,
    ) {
        if let Some(mut p) = Parser::new(text) {
            self.parsed.push(Shelf {
                name: name.to_string(),
                value: p.expr(),
                process,
                line_base,
                extent,
            });
        }
    }

    fn queries(&self) -> HashMap<String, Query<'_>> {
        self.parsed
            .iter()
            .map(|s| (s.name.to_lowercase(), Query::Elsewhere(s)))
            .collect()
    }

    /// The item a Direct Lake expression points at.
    pub fn place(
        &self,
        b: &mut Builder,
        name: &str,
        workspace_id: &str,
        process: ProcessId,
        routines: &Routines,
    ) -> Option<Place> {
        let m = &self
            .parsed
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))?
            .value;
        let mut eval = Eval {
            b,
            workspace_id: workspace_id.to_string(),
            process,
            routines,
            queries: self.queries(),
            outer: None,
            line_base: 0,
            depth: 0,
            steps: 0,
            nth: 0,
        };
        if let Val::Nav(Nav::Place(place)) = eval.eval(m, &Vec::new()) {
            return Some(place);
        }
        onelake(b, m)
    }

    /// An import partition's source.
    pub fn table(
        &self,
        b: &mut Builder,
        text: &str,
        workspace_id: &str,
        process: ProcessId,
        routines: &Routines,
        line_base: u32,
    ) -> Relation {
        let Some(mut p) = Parser::new(text) else {
            return Relation::opaque(UnknownReason::NotParsed, text, line_base + 1);
        };
        let m = p.expr();
        let mut eval = Eval {
            b,
            workspace_id: workspace_id.to_string(),
            process,
            routines,
            queries: self.queries(),
            outer: None,
            line_base,
            depth: 0,
            steps: 0,
            nth: 0,
        };
        match eval.eval(&m, &Vec::new()) {
            Val::Table(t) => t.rel,
            _ => Relation::opaque(UnknownReason::NotFollowed, text, line_base + 1),
        }
    }
}

/// `AzureStorage.DataLake("https://onelake…/workspace/item")`
fn onelake(b: &Builder, m: &M) -> Option<Place> {
    fn url(m: &M, depth: usize) -> Option<&str> {
        if depth > MAX_DEPTH {
            return None;
        }
        match &m.e {
            E::Call(f, args) if f.e == E::Name("AzureStorage.DataLake".into()) => {
                literal(args.first())
            }
            E::Let(binds, body) => binds
                .iter()
                .find_map(|(_, v)| url(v, depth + 1))
                .or_else(|| url(body, depth + 1)),
            _ => None,
        }
    }
    let url = url(m, 0)?;
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    if !host.to_lowercase().contains("onelake") {
        return None;
    }
    let mut parts = path.split('/').filter(|s| !s.is_empty());
    let (workspace, item) = (parts.next()?, parts.next()?);
    let found = super::openlineage::onelake_item(b, workspace, item);
    Some(found.map_or_else(
        || Place::External(format!("OneLake item {item}")),
        Place::Item,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_in_native_queries_end_at_the_line() {
        assert_eq!(
            escapes("select a --x#(lf)from t#(cr,lf)"),
            "select a --x\nfrom t\n"
        );
    }

    #[test]
    fn odd_input_never_panics() {
        for src in [
            "let",
            "let a =",
            "[",
            "{",
            "a[",
            "#\"",
            "(",
            "each",
            "x{[a=",
            "if",
            "é[ü]",
            "...",
            "type table [",
        ] {
            if let Some(mut p) = Parser::new(src) {
                p.expr();
            }
            section(src);
        }
        let deep = "(".repeat(4000);
        if let Some(mut p) = Parser::new(&deep) {
            p.expr();
        }
    }
}
