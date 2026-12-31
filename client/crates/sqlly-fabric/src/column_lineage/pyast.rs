//! A small Python reader: enough of the language to follow DataFrame code in
//! a notebook, and nothing that runs it. Anything outside the subset becomes
//! [`Py::Other`], which every consumer treats as unknown.

use super::lit::{Bit, Lit};

#[derive(Clone, Debug, PartialEq)]
pub enum Py {
    Name(Lit),
    Str(Lit),
    /// An f-string: literal text, or an expression in braces.
    FStr(Vec<FPart>),
    Num(String),
    /// `None`, `True`, `False`.
    Const,
    Attr(Box<Py>, Lit),
    Call(Box<Py>, Vec<Py>, Vec<(Lit, Py)>),
    Index(Box<Py>, Box<Py>),
    /// A list, tuple or set display.
    List(Vec<Py>),
    Dict(Vec<(Py, Py)>),
    /// Any operator; `op` is its text.
    Bin(String, Box<Py>, Box<Py>),
    Unary(Box<Py>),
    /// `a if cond else b`
    IfElse(Box<Py>, Box<Py>, Box<Py>),
    /// `*args`
    Star(Box<Py>),
    /// `name := value`
    Walrus(Lit, Box<Py>),
    /// `a:b:c` inside an index; the parts that are given.
    Slice(Vec<Py>),
    /// `lambda a, b: body`, with its text.
    Lambda(Vec<(String, Option<Py>)>, Box<Py>, String),
    /// A comprehension or generator, with its text.
    Comp(Box<Comp>, String),
    /// Anything else, as text.
    Other(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Comp {
    pub item: Py,
    /// The value of a dict comprehension.
    pub value: Option<Py>,
    /// `for target in iter`, then its conditions.
    pub clauses: Vec<(Py, Py, Vec<Py>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FPart {
    Text(Lit),
    Expr(Py),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Stmt {
    Expr {
        value: Py,
        line: u32,
        text: String,
    },
    Assign {
        targets: Vec<Py>,
        value: Py,
        line: u32,
        text: String,
    },
    /// `import a.b as c` is `("c", "a.b")`; `from a import b` is
    /// `("b", "a.b")`; `from a import *` is `("*", "a")`. With
    /// its line.
    Import(Vec<(String, String)>, u32),
    If {
        body: Vec<Stmt>,
        orelse: Vec<Stmt>,
    },
    For {
        target: Py,
        iter: Py,
        body: Vec<Stmt>,
        line: u32,
        text: String,
    },
    While {
        body: Vec<Stmt>,
    },
    /// `with` and `try`: the body runs once.
    Block {
        body: Vec<Stmt>,
        /// `except` bodies, which may run after part of the body.
        handlers: Vec<Stmt>,
    },
    Def {
        name: String,
        params: Vec<(String, Option<Py>)>,
        body: Vec<Stmt>,
        line: u32,
        text: String,
    },
    Return {
        value: Option<Py>,
        line: u32,
        text: String,
    },
    /// `global a, b`
    Global(Vec<String>),
    /// A line this reader has no shape for.
    Unread {
        line: u32,
        text: String,
    },
    Pass,
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Name(Lit),
    Num(String),
    Str(Lit),
    FStr(Lit),
    Op(String),
}

#[derive(Clone, Debug)]
struct LogicalLine {
    indent: usize,
    line: u32,
    toks: Vec<Tok>,
    text: String,
}

const OPS: &[&str] = &[
    "**=", "//=", ">>=", "<<=", "...", "**", "//", ">>", "<<", "<=", ">=", "==", "!=", "->", "+=",
    "-=", "*=", "/=", "%=", "&=", "|=", "^=", ":=",
];

/// Splits source into logical lines. `None` when a string never ends.
fn lines(src: &str) -> Option<Vec<LogicalLine>> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut toks: Vec<Tok> = Vec::new();
    let mut depth = 0usize;
    let mut line = 1u32;
    let mut start_line = 1u32;
    let mut start_at = 0usize;
    let mut indent = 0usize;
    let mut at_line_start = true;
    let mut i = 0;
    let written = |text: String, from: usize, line: u32, crossed: u32, plain: bool| {
        Lit::at(
            text,
            Bit {
                from: 0,
                line,
                end: line + crossed,
                site: from as u32 + 1,
                plain,
                fixed: None,
            },
        )
    };
    let flush =
        |toks: &mut Vec<Tok>, indent, line, from: usize, to: usize, out: &mut Vec<LogicalLine>| {
            if !toks.is_empty() {
                out.push(LogicalLine {
                    indent,
                    line,
                    toks: std::mem::take(toks),
                    text: chars[from..to]
                        .iter()
                        .collect::<String>()
                        .trim()
                        .to_string(),
                });
            }
        };
    while i < chars.len() {
        let c = chars[i];
        if at_line_start && depth == 0 {
            let mut width = 0;
            while let Some(c) = chars.get(i) {
                match c {
                    ' ' => width += 1,
                    '\t' => width += 8 - width % 8,
                    _ => break,
                }
                i += 1;
            }
            at_line_start = false;
            if toks.is_empty() {
                indent = width;
                start_line = line;
                start_at = i;
            }
            continue;
        }
        match c {
            '\n' => {
                if depth == 0 {
                    flush(&mut toks, indent, start_line, start_at, i, &mut out);
                    at_line_start = true;
                }
                line += 1;
                i += 1;
            }
            '\r' | ' ' | '\t' | '\u{c}' => i += 1,
            '\\' if chars.get(i + 1) == Some(&'\n') => {
                line += 1;
                i += 2;
            }
            '\\' if chars.get(i + 1) == Some(&'\r') && chars.get(i + 2) == Some(&'\n') => {
                line += 1;
                i += 3;
            }
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            ';' if depth == 0 => {
                flush(&mut toks, indent, start_line, start_at, i, &mut out);
                i += 1;
                start_line = line;
                start_at = i;
            }
            '\'' | '"' => {
                let (s, next, crossed, plain) = string(&chars, i, false)?;
                toks.push(Tok::Str(written(s, i, line, crossed, plain)));
                line += crossed;
                i = next;
            }
            c if c.is_alphabetic() || c == '_' => {
                let from = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[from..i].iter().collect();
                let prefix = word.to_lowercase();
                if matches!(chars.get(i), Some('\'' | '"'))
                    && matches!(
                        prefix.as_str(),
                        "r" | "b" | "u" | "f" | "rb" | "br" | "fr" | "rf"
                    )
                {
                    let raw = prefix.contains('r');
                    let (s, next, crossed, plain) = string(&chars, i, raw)?;
                    let s = written(s, i, line, crossed, plain);
                    toks.push(if prefix.contains('f') {
                        Tok::FStr(s)
                    } else {
                        Tok::Str(s)
                    });
                    line += crossed;
                    i = next;
                } else {
                    toks.push(Tok::Name(written(word, from, line, 0, true)));
                }
            }
            c if c.is_ascii_digit() => {
                let from = i;
                while i < chars.len()
                    && (chars[i].is_alphanumeric() || chars[i] == '.' || chars[i] == '_')
                {
                    i += 1;
                }
                toks.push(Tok::Num(chars[from..i].iter().collect()));
            }
            _ => {
                let op = OPS
                    .iter()
                    .find(|op| {
                        op.chars()
                            .enumerate()
                            .all(|(k, o)| chars.get(i + k) == Some(&o))
                    })
                    .map_or_else(|| c.to_string(), |s| (*s).to_string());
                match op.as_str() {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth = depth.saturating_sub(1),
                    _ => {}
                }
                i += op.chars().count();
                toks.push(Tok::Op(op));
            }
        }
    }
    flush(
        &mut toks,
        indent,
        start_line,
        start_at,
        chars.len(),
        &mut out,
    );
    Some(out)
}

/// Reads a string literal at `i` (on its quote). Returns the text, the index
/// after it, how many lines it crossed, and whether it is written as it reads.
fn string(chars: &[char], i: usize, raw: bool) -> Option<(String, usize, u32, bool)> {
    let q = chars[i];
    let triple = chars.get(i + 1) == Some(&q) && chars.get(i + 2) == Some(&q);
    let mut j = i + if triple { 3 } else { 1 };
    let mut out = String::new();
    let mut crossed = 0;
    let mut plain = true;
    loop {
        let c = *chars.get(j)?;
        if c == '\\' && !raw {
            plain = false;
            let next = *chars.get(j + 1)?;
            match next {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => {}
                '\n' => crossed += 1,
                '\\' | '\'' | '"' => out.push(next),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            j += 2;
            continue;
        }
        if c == q {
            if !triple {
                return Some((out, j + 1, crossed, plain));
            }
            if chars.get(j + 1) == Some(&q) && chars.get(j + 2) == Some(&q) {
                return Some((out, j + 3, crossed, plain));
            }
        }
        if c == '\n' {
            if !triple {
                return None;
            }
            crossed += 1;
        }
        out.push(c);
        j += 1;
    }
}

/// Parses a cell. `None` when it is not readable as Python at all.
pub fn parse(src: &str) -> Option<Vec<Stmt>> {
    let lines = lines(src)?;
    let mut at = 0;
    let base = lines.first().map_or(0, |l| l.indent);
    Some(block(&lines, &mut at, base, 0))
}

/// Block nesting at which the rest is reported unread.
const MAX_BLOCKS: usize = 40;

fn block(lines: &[LogicalLine], at: &mut usize, indent: usize, depth: usize) -> Vec<Stmt> {
    let mut out = Vec::new();
    while let Some(l) = lines.get(*at) {
        if l.indent < indent {
            break;
        }
        if depth > MAX_BLOCKS {
            out.push(Stmt::Unread {
                line: l.line,
                text: l.text.clone(),
            });
            *at += 1;
            continue;
        }
        *at += 1;
        statement(lines, at, l, depth, &mut out);
    }
    out
}

/// The indented block under a header, or what follows its `:` on the line.
fn suite(
    lines: &[LogicalLine],
    at: &mut usize,
    header: &LogicalLine,
    colon: Option<usize>,
    depth: usize,
) -> Vec<Stmt> {
    if let Some(colon) = colon
        && colon + 1 < header.toks.len()
    {
        let inline = LogicalLine {
            toks: header.toks[colon + 1..].to_vec(),
            ..header.clone()
        };
        let mut out = Vec::new();
        let mut none = lines.len();
        statement(lines, &mut none, &inline, depth + 1, &mut out);
        return out;
    }
    match lines.get(*at) {
        Some(next) if next.indent > header.indent => block(lines, at, next.indent, depth + 1),
        _ => Vec::new(),
    }
}

/// The header's own `:`, outside brackets and lambdas.
fn header_colon(toks: &[Tok]) -> Option<usize> {
    let mut depth = 0usize;
    let mut lambdas = 0usize;
    for (i, t) in toks.iter().enumerate() {
        match t {
            Tok::Op(o) => match o.as_str() {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                ":" if depth == 0 && lambdas > 0 => lambdas -= 1,
                ":" if depth == 0 => return Some(i),
                _ => {}
            },
            Tok::Name(n) if n == "lambda" && depth == 0 => lambdas += 1,
            _ => {}
        }
    }
    None
}

fn starts(l: Option<&LogicalLine>, indent: usize, word: &str) -> bool {
    l.is_some_and(|l| l.indent == indent && l.toks.first() == Some(&Tok::Name(word.into())))
}

fn statement(
    lines: &[LogicalLine],
    at: &mut usize,
    l: &LogicalLine,
    depth: usize,
    out: &mut Vec<Stmt>,
) {
    let first = match l.toks.first() {
        Some(Tok::Name(n)) => n.as_str(),
        _ => "",
    };
    let colon = header_colon(&l.toks);
    match first {
        "import" => out.push(Stmt::Import(import(&l.toks[1..]), l.line)),
        "from" => out.push(Stmt::Import(from_import(&l.toks[1..]), l.line)),
        "if" | "elif" => {
            out.push(looked_at(l, 1, colon));
            let body = suite(lines, at, l, colon, depth);
            let mut orelse = Vec::new();
            if starts(lines.get(*at), l.indent, "elif") {
                let next = lines[*at].clone();
                *at += 1;
                statement(lines, at, &next, depth + 1, &mut orelse);
            } else if starts(lines.get(*at), l.indent, "else") {
                let next = lines[*at].clone();
                *at += 1;
                orelse = suite(lines, at, &next, header_colon(&next.toks), depth);
            }
            out.push(Stmt::If { body, orelse });
        }
        "for" => {
            let end = colon.unwrap_or(l.toks.len());
            let split = l.toks[..end]
                .iter()
                .position(|t| *t == Tok::Name("in".into()));
            let body = suite(lines, at, l, colon, depth);
            match split {
                Some(split) => out.push(Stmt::For {
                    target: expr_of(&l.toks[1..split]),
                    iter: expr_of(&l.toks[split + 1..end]),
                    body,
                    line: l.line,
                    text: l.text.clone(),
                }),
                None => out.push(Stmt::Unread {
                    line: l.line,
                    text: l.text.clone(),
                }),
            }
        }
        "while" => {
            out.push(looked_at(l, 1, colon));
            let body = suite(lines, at, l, colon, depth);
            out.push(Stmt::While { body });
        }
        "with" => {
            let end = colon.unwrap_or(l.toks.len());
            for item in split_top(&l.toks[1.min(end)..end]) {
                let name = item.iter().position(|t| *t == Tok::Name("as".into()));
                let value = expr_of(&item[..name.unwrap_or(item.len())]);
                let (line, text) = (l.line, l.text.clone());
                out.push(match name {
                    Some(at) => Stmt::Assign {
                        targets: vec![expr_of(&item[at + 1..])],
                        value,
                        line,
                        text,
                    },
                    None => Stmt::Expr { value, line, text },
                });
            }
            let body = suite(lines, at, l, colon, depth);
            out.push(Stmt::Block {
                body,
                handlers: Vec::new(),
            });
        }
        "try" => {
            let mut body = suite(lines, at, l, colon, depth);
            let mut handlers = Vec::new();
            loop {
                let next = lines.get(*at).cloned();
                let Some(next) = next.filter(|n| n.indent == l.indent) else {
                    break;
                };
                let word = match next.toks.first() {
                    Some(Tok::Name(n)) => n.clone(),
                    _ => break,
                };
                match word.as_str() {
                    "except" => {
                        *at += 1;
                        handlers.extend(suite(lines, at, &next, header_colon(&next.toks), depth));
                    }
                    "else" | "finally" => {
                        *at += 1;
                        body.extend(suite(lines, at, &next, header_colon(&next.toks), depth));
                    }
                    _ => break,
                }
            }
            out.push(Stmt::Block { body, handlers });
        }
        // An `else` on a `for` or `while`, or one whose `if` was not read.
        "else" | "finally" | "except" => {
            let body = suite(lines, at, l, colon, depth);
            out.push(Stmt::If {
                body,
                orelse: Vec::new(),
            });
        }
        "def" | "async" => {
            let skip = if first == "async" { 2 } else { 1 };
            let from = *at;
            let body = suite(lines, at, l, colon, depth);
            let text = with_body(lines, l, from, *at);
            let name = match l.toks.get(skip) {
                Some(Tok::Name(n)) => n.to_string(),
                _ => String::new(),
            };
            out.push(Stmt::Def {
                name,
                params: params(
                    l.toks
                        .get(skip + 1..colon.unwrap_or(l.toks.len()))
                        .unwrap_or(&[]),
                ),
                body,
                line: l.line,
                text,
            });
        }
        "class" => {
            // Which object a method runs on is not followed.
            let from = *at;
            let _ = suite(lines, at, l, colon, depth);
            out.push(Stmt::Unread {
                line: l.line,
                text: with_body(lines, l, from, *at),
            });
        }
        "return" => {
            let value = (l.toks.len() > 1).then(|| expr_of(&l.toks[1..]));
            out.push(Stmt::Return {
                value,
                line: l.line,
                text: l.text.clone(),
            });
        }
        "assert" => out.push(looked_at(l, 1, None)),
        "global" | "nonlocal" => out.push(Stmt::Global(
            l.toks[1..]
                .iter()
                .filter_map(|t| match t {
                    Tok::Name(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect(),
        )),
        "pass" | "break" | "continue" | "del" | "raise" => {
            out.push(Stmt::Pass);
        }
        _ if matches!(l.toks.first(), Some(Tok::Op(o)) if o == "@") => out.push(Stmt::Pass),
        _ => out.push(simple(l)),
    }
}

/// A header and its block, each line where it was: what is said about the
/// text can then say which lines.
fn with_body(lines: &[LogicalLine], header: &LogicalLine, from: usize, to: usize) -> String {
    let mut text = header.text.clone();
    let mut line = header.line + text.matches('\n').count() as u32;
    for l in &lines[from.min(lines.len())..to.min(lines.len())] {
        while line < l.line {
            text.push('\n');
            line += 1;
        }
        text.push_str(&l.text);
        line += l.text.matches('\n').count() as u32;
    }
    text
}

/// A condition: read for the columns it names.
fn looked_at(l: &LogicalLine, from: usize, to: Option<usize>) -> Stmt {
    let end = to.unwrap_or(l.toks.len());
    Stmt::Expr {
        value: expr_of(l.toks.get(from..end).unwrap_or(&[])),
        line: l.line,
        text: l.text.clone(),
    }
}

/// Splits at commas outside brackets.
fn split_top(toks: &[Tok]) -> Vec<&[Tok]> {
    let mut depth = 0usize;
    let mut from = 0;
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if let Tok::Op(o) = t {
            match o.as_str() {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                "," if depth == 0 => {
                    out.push(&toks[from..i]);
                    from = i + 1;
                }
                _ => {}
            }
        }
    }
    out.push(&toks[from..]);
    out
}

fn simple(l: &LogicalLine) -> Stmt {
    let mut depth = 0usize;
    let mut cuts = Vec::new();
    let mut colon = None;
    let mut augmented = None;
    for (i, t) in l.toks.iter().enumerate() {
        // What follows is the lambda's own: `f = lambda a, b=1: a`.
        if depth == 0 && matches!(t, Tok::Name(n) if n == "lambda") {
            break;
        }
        if let Tok::Op(o) = t {
            match o.as_str() {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                "=" if depth == 0 => cuts.push(i),
                ":" if depth == 0 && colon.is_none() => colon = Some(i),
                "+=" | "-=" | "*=" | "/=" | "|=" | "&=" | "%=" | "//=" | "**=" if depth == 0 => {
                    augmented = Some(i);
                }
                _ => {}
            }
        }
    }
    let (line, text) = (l.line, l.text.clone());
    if let Some(i) = augmented {
        let target = expr_of(&l.toks[..i]);
        let Tok::Op(op) = &l.toks[i] else {
            return Stmt::Pass;
        };
        return Stmt::Assign {
            value: Py::Bin(
                op.trim_end_matches('=').to_string(),
                Box::new(target.clone()),
                Box::new(expr_of(&l.toks[i + 1..])),
            ),
            targets: vec![target],
            line,
            text,
        };
    }
    let Some(last) = cuts.last() else {
        // `x: int` declares and assigns nothing.
        if colon.is_some() && !matches!(l.toks.first(), Some(Tok::Name(n)) if n == "lambda") {
            return Stmt::Pass;
        }
        return Stmt::Expr {
            value: expr_of(&l.toks),
            line,
            text,
        };
    };
    let mut targets = Vec::new();
    let mut from = 0;
    for cut in &cuts {
        let to = match colon {
            Some(c) if c > from && c < *cut => c,
            _ => *cut,
        };
        targets.push(expr_of(&l.toks[from..to]));
        from = cut + 1;
    }
    Stmt::Assign {
        targets,
        value: expr_of(&l.toks[last + 1..]),
        line,
        text,
    }
}

fn dotted(toks: &[Tok], i: &mut usize) -> String {
    let mut out = String::new();
    while let Some(t) = toks.get(*i) {
        match t {
            Tok::Name(n) if n != "import" && n != "as" => out.push_str(n),
            Tok::Op(o) if o == "." || o == "..." => out.push_str(o),
            _ => break,
        }
        *i += 1;
    }
    out
}

fn import(toks: &[Tok]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let path = dotted(toks, &mut i);
        if toks.get(i) == Some(&Tok::Name("as".into())) {
            if let Some(Tok::Name(n)) = toks.get(i + 1) {
                out.push((n.to_string(), path));
            }
            i += 2;
        } else if !path.is_empty() {
            // `import a.b` binds `a`.
            let head = path.split('.').next().unwrap_or(&path).to_string();
            out.push((head.clone(), head));
        }
        i += 1;
    }
    out
}

fn from_import(toks: &[Tok]) -> Vec<(String, String)> {
    let mut i = 0;
    let module = dotted(toks, &mut i);
    if toks.get(i) != Some(&Tok::Name("import".into())) {
        return Vec::new();
    }
    i += 1;
    let mut out = Vec::new();
    while let Some(t) = toks.get(i) {
        match t {
            Tok::Op(o) if o == "*" => out.push(("*".into(), module.clone())),
            Tok::Name(n) => {
                let path = format!("{module}.{n}");
                if toks.get(i + 1) == Some(&Tok::Name("as".into())) {
                    if let Some(Tok::Name(alias)) = toks.get(i + 2) {
                        out.push((alias.to_string(), path));
                    }
                    i += 2;
                } else {
                    out.push((n.to_string(), path));
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// `(a, b: str = "x", *rest)` as names with defaults.
fn params(toks: &[Tok]) -> Vec<(String, Option<Py>)> {
    let Some(open) = toks.iter().position(|t| *t == Tok::Op("(".into())) else {
        return Vec::new();
    };
    let mut depth = 0usize;
    let mut pieces: Vec<Vec<Tok>> = vec![Vec::new()];
    for t in &toks[open..] {
        if let Tok::Op(o) = t {
            match o.as_str() {
                "(" | "[" | "{" => {
                    depth += 1;
                    if depth == 1 {
                        continue;
                    }
                }
                ")" | "]" | "}" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                "," if depth == 1 => {
                    pieces.push(Vec::new());
                    continue;
                }
                _ => {}
            }
        }
        if let Some(p) = pieces.last_mut() {
            p.push(t.clone());
        }
    }
    pieces
        .iter()
        .filter_map(|p| {
            let Some(Tok::Name(name)) = p.first() else {
                return None;
            };
            let default = p
                .iter()
                .position(|t| *t == Tok::Op("=".into()))
                .map(|i| expr_of(&p[i + 1..]));
            Some((name.to_string(), default))
        })
        .collect()
}

fn expr_of(toks: &[Tok]) -> Py {
    let mut p = Exprs {
        toks,
        at: 0,
        depth: 0,
    };
    let first = p.ternary();
    if p.peek_op(",") {
        let mut list = vec![first];
        while p.eat(",") {
            if p.at >= toks.len() {
                break;
            }
            list.push(p.ternary());
        }
        return if p.at >= toks.len() {
            Py::List(list)
        } else {
            Py::Other(text(toks))
        };
    }
    if p.at < toks.len() {
        return Py::Other(text(toks));
    }
    first
}

fn text(toks: &[Tok]) -> String {
    toks.iter()
        .map(|t| match t {
            Tok::Num(s) | Tok::Op(s) => s.clone(),
            Tok::Name(s) => s.to_string(),
            Tok::Str(s) | Tok::FStr(s) => format!("\"{s}\""),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

struct Exprs<'t> {
    toks: &'t [Tok],
    at: usize,
    depth: usize,
}

/// Binary operators by precedence, loosest first.
const LEVELS: &[&[&str]] = &[
    &["|"],
    &["^"],
    &["&"],
    &["<<", ">>"],
    &["+", "-"],
    &["*", "/", "//", "%", "@"],
];

/// Expression nesting at which the rest is reported unread.
const MAX_NEST: usize = 60;
/// Calls chained in one expression before the rest is reported unread.
const MAX_CHAIN: usize = 2_000;

impl Exprs<'_> {
    fn peek_op(&self, op: &str) -> bool {
        matches!(self.toks.get(self.at), Some(Tok::Op(o)) if o == op)
    }

    fn peek_name(&self, name: &str) -> bool {
        matches!(self.toks.get(self.at), Some(Tok::Name(n)) if n == name)
    }

    fn eat(&mut self, op: &str) -> bool {
        let hit = self.peek_op(op);
        self.at += usize::from(hit);
        hit
    }

    fn eat_name(&mut self, name: &str) -> bool {
        let hit = self.peek_name(name);
        self.at += usize::from(hit);
        hit
    }

    fn rest(&mut self) -> Py {
        let out = Py::Other(text(&self.toks[self.at.min(self.toks.len())..]));
        self.at = self.toks.len();
        out
    }

    fn ternary(&mut self) -> Py {
        if self.depth > MAX_NEST {
            return self.rest();
        }
        self.depth += 1;
        let out = self.ternary_inner();
        self.depth -= 1;
        out
    }

    fn ternary_inner(&mut self) -> Py {
        if self.peek_name("lambda") {
            return self.lambda();
        }
        if self.eat("*") || self.eat("**") {
            return Py::Star(Box::new(self.or()));
        }
        let body = self.or();
        if self.peek_op(":=")
            && let Py::Name(n) = &body
        {
            self.at += 1;
            return Py::Walrus(n.clone(), Box::new(self.ternary()));
        }
        if self.eat_name("if") {
            let cond = self.or();
            if self.eat_name("else") {
                let other = self.ternary();
                return Py::IfElse(Box::new(body), Box::new(cond), Box::new(other));
            }
            return self.rest();
        }
        body
    }

    fn lambda(&mut self) -> Py {
        let from = self.at;
        self.at += 1;
        // The names end at the first colon outside brackets.
        let mut depth = 0usize;
        let mut names = vec![Tok::Op("(".into())];
        loop {
            let Some(t) = self.toks.get(self.at) else {
                self.at = from;
                return self.rest();
            };
            if let Tok::Op(o) = t {
                match o.as_str() {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth = depth.saturating_sub(1),
                    ":" if depth == 0 => break,
                    _ => {}
                }
            }
            names.push(t.clone());
            self.at += 1;
        }
        names.push(Tok::Op(")".into()));
        self.at += 1;
        let body = self.ternary();
        Py::Lambda(
            params(&names),
            Box::new(body),
            text(&self.toks[from..self.at.min(self.toks.len())]),
        )
    }

    /// `for x in xs if c …` after an item, up to the closing bracket.
    fn comprehension(&mut self, from: usize, item: Py, value: Option<Py>) -> Py {
        let mut clauses = Vec::new();
        loop {
            self.eat_name("async");
            if !self.eat_name("for") {
                break;
            }
            let start = self.at;
            while self.at < self.toks.len() && !self.peek_name("in") {
                self.at += 1;
            }
            let target = expr_of(&self.toks[start.min(self.at)..self.at]);
            self.at += 1;
            let iter = self.or();
            let mut conds = Vec::new();
            while self.eat_name("if") {
                let c = self.or();
                conds.push(match c {
                    Py::Name(n) if self.eat(":=") => Py::Walrus(n, Box::new(self.or())),
                    c => c,
                });
            }
            clauses.push((target, iter, conds));
        }
        let whole = text(&self.toks[from.min(self.toks.len())..self.at.min(self.toks.len())]);
        Py::Comp(
            Box::new(Comp {
                item,
                value,
                clauses,
            }),
            whole,
        )
    }

    fn comprehends(&self) -> bool {
        self.peek_name("for") || self.peek_name("async")
    }

    /// What stands between `[` and `]`.
    fn subscript(&mut self) -> Option<Py> {
        let mut out = Vec::new();
        let mut many = false;
        loop {
            let mut parts = Vec::new();
            let mut sliced = false;
            loop {
                if self.eat(":") {
                    sliced = true;
                } else if self.peek_op(",") || self.peek_op("]") {
                    break;
                } else if self.at >= self.toks.len() {
                    return None;
                } else {
                    let before = self.at;
                    parts.push(self.ternary());
                    if self.at == before
                        || !(self.peek_op(":") || self.peek_op(",") || self.peek_op("]"))
                    {
                        return None;
                    }
                }
            }
            if sliced {
                out.push(Py::Slice(parts));
            } else {
                out.extend(parts);
            }
            if self.eat(",") {
                many = true;
            }
            if self.eat("]") {
                break;
            }
        }
        if many || out.len() != 1 {
            return Some(Py::List(out));
        }
        out.pop()
    }

    fn or(&mut self) -> Py {
        let mut left = self.and();
        while self.eat_name("or") {
            let right = self.and();
            left = Py::Bin("or".into(), Box::new(left), Box::new(right));
        }
        left
    }

    fn and(&mut self) -> Py {
        let mut left = self.not();
        while self.eat_name("and") {
            let right = self.not();
            left = Py::Bin("and".into(), Box::new(left), Box::new(right));
        }
        left
    }

    fn not(&mut self) -> Py {
        let mut negated = false;
        while self.eat_name("not") {
            negated = true;
        }
        if negated {
            return Py::Unary(Box::new(self.not()));
        }
        let mut left = self.level(0);
        loop {
            let op = match self.toks.get(self.at) {
                Some(Tok::Op(o)) if ["==", "!=", "<", ">", "<=", ">="].contains(&o.as_str()) => {
                    o.clone()
                }
                Some(Tok::Name(n)) if n == "in" || n == "is" => n.to_string(),
                Some(Tok::Name(n))
                    if n == "not"
                        && self.toks.get(self.at + 1) == Some(&Tok::Name("in".into())) =>
                {
                    self.at += 1;
                    "in".to_string()
                }
                _ => return left,
            };
            self.at += 1;
            self.eat_name("not");
            let right = self.level(0);
            left = Py::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn level(&mut self, n: usize) -> Py {
        let Some(ops) = LEVELS.get(n) else {
            return self.unary();
        };
        let mut left = self.level(n + 1);
        loop {
            let op = match self.toks.get(self.at) {
                Some(Tok::Op(o)) if ops.contains(&o.as_str()) => o.clone(),
                _ => return left,
            };
            self.at += 1;
            let right = self.level(n + 1);
            left = Py::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn unary(&mut self) -> Py {
        let mut signed = false;
        while self.eat("-") || self.eat("+") || self.eat("~") {
            signed = true;
        }
        let mut base = self.postfix();
        // Read left to right: only which names appear matters here.
        while self.eat("**") {
            while self.eat("-") || self.eat("+") || self.eat("~") {}
            let right = self.postfix();
            base = Py::Bin("**".into(), Box::new(base), Box::new(right));
        }
        if signed {
            return Py::Unary(Box::new(base));
        }
        base
    }

    fn postfix(&mut self) -> Py {
        let mut e = self.atom();
        let mut links = 0;
        loop {
            links += 1;
            if links > MAX_CHAIN {
                return self.rest();
            }
            if self.eat(".") {
                match self.toks.get(self.at) {
                    Some(Tok::Name(n)) => {
                        e = Py::Attr(Box::new(e), n.clone());
                        self.at += 1;
                    }
                    _ => return self.rest(),
                }
            } else if self.eat("(") {
                let mut args = Vec::new();
                let mut named = Vec::new();
                while !self.eat(")") {
                    if self.at >= self.toks.len() {
                        return Py::Other(text(self.toks));
                    }
                    let keyword = match (self.toks.get(self.at), self.toks.get(self.at + 1)) {
                        (Some(Tok::Name(n)), Some(Tok::Op(o))) if o == "=" => Some(n.clone()),
                        _ => None,
                    };
                    if let Some(k) = keyword {
                        self.at += 2;
                        let v = self.ternary();
                        named.push((k, v));
                    } else {
                        let from = self.at;
                        let v = self.ternary();
                        args.push(if self.comprehends() {
                            self.comprehension(from, v, None)
                        } else {
                            v
                        });
                    }
                    if !self.eat(",") && !self.peek_op(")") {
                        return self.rest();
                    }
                }
                e = Py::Call(Box::new(e), args, named);
            } else if self.eat("[") {
                match self.subscript() {
                    Some(ix) => e = Py::Index(Box::new(e), Box::new(ix)),
                    None => return self.rest(),
                }
            } else {
                return e;
            }
        }
    }

    /// Moves to the bracket that closes the current one.
    fn skip_to_close(&mut self) {
        let mut depth = 0usize;
        while let Some(t) = self.toks.get(self.at) {
            if let Tok::Op(o) = t {
                match o.as_str() {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" if depth == 0 => return,
                    ")" | "]" | "}" => depth -= 1,
                    _ => {}
                }
            }
            self.at += 1;
        }
    }

    fn items(&mut self, close: &str) -> Option<Vec<Py>> {
        let mut out = Vec::new();
        while !self.eat(close) {
            if self.at >= self.toks.len() {
                return None;
            }
            out.push(self.ternary());
            if !self.eat(",") && !self.peek_op(close) {
                return None;
            }
        }
        Some(out)
    }

    fn atom(&mut self) -> Py {
        let Some(t) = self.toks.get(self.at).cloned() else {
            return Py::Other(String::new());
        };
        let from = self.at;
        self.at += 1;
        match t {
            Tok::Name(n) => match n.as_str() {
                "None" | "True" | "False" => Py::Const,
                "await" => self.postfix(),
                _ => Py::Name(n),
            },
            Tok::Num(n) => Py::Num(n),
            Tok::Str(_) | Tok::FStr(_) => {
                self.at = from;
                self.strings()
            }
            Tok::Op(o) => match o.as_str() {
                "(" => {
                    if self.eat(")") {
                        return Py::List(Vec::new());
                    }
                    let first = self.ternary();
                    let first = if self.comprehends() {
                        self.comprehension(from + 1, first, None)
                    } else {
                        first
                    };
                    if self.eat(")") {
                        return first;
                    }
                    if self.eat(",") {
                        let mut list = vec![first];
                        return match self.items(")") {
                            Some(rest) => {
                                list.extend(rest);
                                Py::List(list)
                            }
                            None => Py::Other(text(&self.toks[from..self.at.min(self.toks.len())])),
                        };
                    }
                    self.skip_to_close();
                    self.eat(")");
                    Py::Other(text(&self.toks[from..self.at.min(self.toks.len())]))
                }
                "[" => {
                    if self.eat("]") {
                        return Py::List(Vec::new());
                    }
                    let first = self.ternary();
                    if self.comprehends() {
                        let c = self.comprehension(from + 1, first, None);
                        if self.eat("]") {
                            return c;
                        }
                    } else if self.eat("]") {
                        return Py::List(vec![first]);
                    } else if self.eat(",")
                        && let Some(rest) = self.items("]")
                    {
                        let mut list = vec![first];
                        list.extend(rest);
                        return Py::List(list);
                    }
                    self.skip_to_close();
                    self.eat("]");
                    Py::Other(text(&self.toks[from..self.at.min(self.toks.len())]))
                }
                "{" => {
                    let mut entries = Vec::new();
                    loop {
                        if self.eat("}") {
                            return Py::Dict(entries);
                        }
                        let k = self.ternary();
                        if self.comprehends() {
                            let c = self.comprehension(from + 1, k, None);
                            if self.eat("}") {
                                return c;
                            }
                        } else if self.eat(":") {
                            let v = self.ternary();
                            if self.comprehends() {
                                let c = self.comprehension(from + 1, k, Some(v));
                                if self.eat("}") {
                                    return c;
                                }
                                self.skip_to_close();
                                self.eat("}");
                                return Py::Other(text(
                                    &self.toks[from..self.at.min(self.toks.len())],
                                ));
                            }
                            entries.push((k, v));
                            if self.eat(",") || self.peek_op("}") {
                                continue;
                            }
                        } else if self.eat(",") || self.peek_op("}") {
                            // A set display: treat it as a list.
                            let mut list = vec![k];
                            return match self.items("}") {
                                Some(rest) => {
                                    list.extend(rest);
                                    Py::List(list)
                                }
                                None => {
                                    Py::Other(text(&self.toks[from..self.at.min(self.toks.len())]))
                                }
                            };
                        }
                        self.skip_to_close();
                        self.eat("}");
                        return Py::Other(text(&self.toks[from..self.at.min(self.toks.len())]));
                    }
                }
                _ => Py::Other(o),
            },
        }
    }

    /// Adjacent literals join, as Python joins them.
    fn strings(&mut self) -> Py {
        let mut parts: Vec<FPart> = Vec::new();
        while let Some(t) = self.toks.get(self.at) {
            match t {
                Tok::Str(s) => parts.push(FPart::Text(s.clone())),
                Tok::FStr(s) => parts.extend(fstring(s)),
                _ => break,
            }
            self.at += 1;
        }
        if parts.iter().all(|p| matches!(p, FPart::Text(_))) {
            let mut all = Lit::default();
            for p in &parts {
                if let FPart::Text(t) = p {
                    all.push(t);
                }
            }
            return Py::Str(all);
        }
        Py::FStr(parts)
    }
}

fn fstring(s: &Lit) -> Vec<FPart> {
    let mut out = Vec::new();
    let mut lit = String::new();
    let mut chars = s.chars().enumerate().peekable();
    // A piece that starts `at` characters into the string.
    let moved = |b: &mut Bit, at: usize| {
        if let Some(whole) = s.bits().first() {
            *b = Bit {
                site: whole.site + b.site + at as u32,
                plain: false,
                ..*whole
            };
        }
    };
    let piece = |text: String, at: usize| {
        let mut l = Lit::at(text, Bit::default());
        l.move_bits(|b| moved(b, at));
        l
    };
    let mut from = 0;
    while let Some((i, c)) = chars.next() {
        match c {
            '{' if matches!(chars.peek(), Some((_, '{'))) => {
                chars.next();
                lit.push('{');
            }
            '}' if matches!(chars.peek(), Some((_, '}'))) => {
                chars.next();
                lit.push('}');
            }
            '{' => {
                if !lit.is_empty() {
                    out.push(FPart::Text(piece(std::mem::take(&mut lit), from)));
                }
                let mut depth = 0usize;
                let mut inner = String::new();
                for (_, c) in chars.by_ref() {
                    match c {
                        '{' | '(' | '[' => depth += 1,
                        '}' if depth == 0 => break,
                        '}' | ')' | ']' => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    inner.push(c);
                }
                let e = lines(&inner).and_then(|l| l.into_iter().next()).map_or(
                    Py::Other(inner.clone()),
                    |mut l| {
                        for t in &mut l.toks {
                            if let Tok::Name(n) | Tok::Str(n) | Tok::FStr(n) = t {
                                n.move_bits(|b| moved(b, i));
                            }
                        }
                        expr_of(&l.toks)
                    },
                );
                out.push(FPart::Expr(e));
                from = i + inner.chars().count() + 2;
            }
            _ => lit.push(c),
        }
    }
    if !lit.is_empty() {
        out.push(FPart::Text(piece(lit, from)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(src: &str) -> Stmt {
        let mut s = parse(src).expect("readable");
        assert_eq!(s.len(), 1, "{s:?}");
        s.remove(0)
    }

    #[test]
    fn a_chain_over_several_lines_is_one_statement() {
        let s = one("df = (spark.table('a')\n  # note\n  .select('x', \"y\")\n  .limit(5))\n");
        let Stmt::Assign {
            targets,
            value,
            line,
            ..
        } = s
        else {
            panic!("not an assignment");
        };
        assert_eq!(targets, vec![Py::Name("df".into())]);
        assert_eq!(line, 1);
        let Py::Call(f, args, _) = value else {
            panic!()
        };
        assert!(matches!(*f, Py::Attr(_, ref n) if n == "limit"));
        assert_eq!(args, vec![Py::Num("5".into())]);
    }

    #[test]
    fn f_strings_keep_their_holes() {
        let Stmt::Expr { value, .. } = one("f\"a.{t}_{x + 1}{{}}\"") else {
            panic!()
        };
        let Py::FStr(parts) = value else { panic!() };
        assert_eq!(parts[0], FPart::Text("a.".into()));
        assert_eq!(parts[1], FPart::Expr(Py::Name("t".into())));
        assert!(matches!(&parts[3], FPart::Expr(Py::Bin(..))));
        assert_eq!(parts[4], FPart::Text("{}".into()));
    }

    #[test]
    fn blocks_nest_and_comprehensions_are_read() {
        let src = "if a:\n    x = 1\nelif b:\n    x = 2\nelse:\n    x = 3\nfor t in ['a']:\n    y = [c for c in t]\ndef f(df, n=\"k\"):\n    return df\n";
        let s = parse(src).expect("readable");
        // Each condition is a statement of its own, read before its `if`.
        assert_eq!(s.len(), 4);
        let Stmt::If { orelse, .. } = &s[1] else {
            panic!()
        };
        assert!(matches!(&orelse[1], Stmt::If { orelse, .. } if orelse.len() == 1));
        let Stmt::For { body, .. } = &s[2] else {
            panic!()
        };
        assert!(matches!(
            &body[0],
            Stmt::Assign {
                value: Py::Comp(..),
                ..
            }
        ));
        let Stmt::Def { params, .. } = &s[3] else {
            panic!()
        };
        assert_eq!(params[1], ("n".into(), Some(Py::Str("k".into()))));
    }

    #[test]
    fn imports_bind_the_name_python_binds() {
        let s = parse("from pyspark.sql import functions as F, types\nimport pyspark.sql.functions as G\nfrom delta.tables import *\n").expect("readable");
        assert_eq!(
            s[0],
            Stmt::Import(
                vec![
                    ("F".into(), "pyspark.sql.functions".into()),
                    ("types".into(), "pyspark.sql.types".into())
                ],
                1
            )
        );
        assert_eq!(
            s[1],
            Stmt::Import(vec![("G".into(), "pyspark.sql.functions".into())], 2)
        );
        assert_eq!(
            s[2],
            Stmt::Import(vec![("*".into(), "delta.tables".into())], 3)
        );
    }

    #[test]
    fn lambdas_slices_and_the_walrus_have_shapes() {
        let value = |src: &str| match one(src) {
            Stmt::Expr { value, .. } => value,
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            value("(n := f(1))"),
            Py::Walrus(ref n, _) if n == "n"
        ));
        let Py::Lambda(params, body, _) = value("lambda a, b=(1, 2): a.x") else {
            panic!()
        };
        assert_eq!(params.len(), 2);
        assert_eq!(*body, Py::Attr(Box::new(Py::Name("a".into())), "x".into()));
        let Py::Index(_, ix) = value("d.loc[:, 'x']") else {
            panic!()
        };
        assert_eq!(
            *ix,
            Py::List(vec![Py::Slice(Vec::new()), Py::Str("x".into())])
        );
        let Py::Comp(c, _) = value("{k: v for k, v in d.items() if v for w in v}") else {
            panic!()
        };
        assert_eq!((c.clauses.len(), c.clauses[0].2.len()), (2, 1));
        assert!(c.value.is_some());
    }

    #[test]
    fn a_class_keeps_its_text_line_for_line() {
        let Stmt::Unread { text, .. } =
            one("class A:\n\n    def go(self):\n        # c\n        return self.df")
        else {
            panic!()
        };
        assert_eq!(text.lines().nth(4), Some("return self.df"));
    }

    #[test]
    fn odd_input_never_panics() {
        for src in [
            "[x for",
            "{a: b for",
            "x[1:",
            "x[::]",
            "x[,]",
            "lambda",
            "lambda x",
            "(a :=",
            "[for x in y]",
            "f(x for x in y for z",
            "(",
            "x = [",
            "'open",
            "def",
            "for x",
            "a b c",
            "x = = 3",
            "\\",
            "f'{'",
            "{1:2",
            "@",
            "lambda: (",
            "---------x",
            "not not not x",
            "2**2**2",
        ] {
            let _ = parse(src);
        }
        let deep = "(".repeat(5000);
        let _ = parse(&deep);
        let _ = parse(&"-".repeat(50_000));
        let _ = parse(&"not ".repeat(50_000));
        let _ = parse(&format!("x = a{}", ".b()".repeat(50_000)));
        let nest = format!("x = {}1{}", "[".repeat(3000), "]".repeat(3000));
        let _ = parse(&nest);
    }
}
