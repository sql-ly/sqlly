//! Column lineage inside semantic models and reports.
//!
//! A model column is tied to its source by the partition that loads it and
//! its `sourceColumn`, never by the model table's name. DAX is read for the
//! columns and measures it names; what it computes is not evaluated.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

use super::graph::{
    Builder, DatasetId, DatasetKind, Edge, Evidence, NodeId, NodeKind, Place, Process, ProcessId,
    ProcessKind, Site, UnknownReason, Usage, shorten,
};
use super::mentions::{Extent, Spans};
use super::mlang::Expressions;
use super::relation::{Field, Gap, Relation, Write};
use super::scope::{UseSite, find_in, resolved};
use super::sql::{Routines, is_aggregate};
use crate::definition::DecodedDefinition;
use crate::model::{ItemType, ResourceKey};

// ---- TMDL as a tree ------------------------------------------------------

/// One TMDL object or property: `keyword name = value` or `keyword: value`.
#[derive(Clone, Debug, Default, PartialEq)]
struct Obj {
    kw: String,
    name: String,
    value: String,
    line: u32,
    /// Line the value starts on.
    value_line: u32,
    /// Its last line, children included.
    end: u32,
    children: Vec<Obj>,
}

impl Obj {
    fn child(&self, kw: &str) -> Option<&Obj> {
        self.children.iter().find(|c| c.kw.eq_ignore_ascii_case(kw))
    }

    fn at(&self) -> At {
        At::Lines(self.line, self.end)
    }

    fn text(&self, kw: &str) -> Option<String> {
        self.child(kw)
            .map(|c| unquote(&c.value))
            .filter(|v| !v.is_empty())
    }
}

fn unquote(raw: &str) -> String {
    let t = raw.trim();
    for q in ['\'', '"'] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
            return t[1..t.len() - 1].replace(&format!("{q}{q}"), &q.to_string());
        }
    }
    t.to_string()
}

fn indent(line: &str) -> usize {
    let mut spaces = 0;
    let mut tabs = 0;
    for c in line.chars() {
        match c {
            '\t' => tabs += 1,
            ' ' => spaces += 1,
            _ => break,
        }
    }
    tabs + spaces / 4
}

/// Splits `'My name' = expr` or `kw: value` after the keyword.
fn head(line: &str) -> Obj {
    let kw_end = line
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(line.len());
    let (kw, rest) = line.split_at(kw_end);
    let mut out = Obj {
        kw: kw.to_string(),
        ..Obj::default()
    };
    if let Some(v) = rest.strip_prefix(':') {
        out.value = v.trim().to_string();
        return out;
    }
    let rest = rest.trim_start();
    let (name, rest) = if rest.starts_with('\'') {
        let mut end = 1;
        let bytes = rest.as_bytes();
        while end < bytes.len() {
            if bytes[end] == b'\'' {
                if bytes.get(end + 1) == Some(&b'\'') {
                    end += 2;
                    continue;
                }
                end += 1;
                break;
            }
            end += 1;
        }
        rest.split_at(end.min(rest.len()))
    } else {
        rest.split_at(rest.find('=').unwrap_or(rest.len()))
    };
    out.name = unquote(name);
    if let Some(v) = rest.trim_start().strip_prefix('=') {
        out.value = v.trim().to_string();
    }
    out
}

fn tmdl(text: &str) -> Vec<Obj> {
    let lines: Vec<&str> = text.lines().collect();
    let mut at = 0;
    level(&lines, &mut at, 0, 0)
}

fn level(lines: &[&str], at: &mut usize, depth: usize, nest: usize) -> Vec<Obj> {
    let mut out: Vec<Obj> = Vec::new();
    while let Some(raw) = lines.get(*at) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("///") {
            *at += 1;
            continue;
        }
        let d = indent(raw);
        if d < depth {
            break;
        }
        if d > depth {
            match out.last_mut() {
                Some(parent) if nest < 32 => {
                    let children = level(lines, at, d, nest + 1);
                    parent.children.extend(children);
                    parent.end = *at as u32;
                }
                _ => *at += 1,
            }
            continue;
        }
        let mut obj = head(line);
        obj.line = *at as u32 + 1;
        obj.value_line = obj.line;
        *at += 1;
        let opens = line.ends_with('=') && obj.value.is_empty();
        if obj.value == "```" {
            obj.value.clear();
            obj.value_line = *at as u32 + 1;
            while let Some(l) = lines.get(*at) {
                *at += 1;
                if l.trim() == "```" {
                    break;
                }
                obj.value.push_str(l);
                obj.value.push('\n');
            }
        } else if opens {
            obj.value_line = *at as u32 + 1;
            // The value sits two levels in; properties sit one level in.
            while let Some(l) = lines.get(*at) {
                if !l.trim().is_empty() && indent(l) < d + 2 {
                    break;
                }
                *at += 1;
                obj.value.push_str(l);
                obj.value.push('\n');
            }
        }
        obj.end = *at as u32;
        out.push(obj);
    }
    out
}

// ---- the model -----------------------------------------------------------

/// Where a piece of a model is written.
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    /// First and last line.
    Lines(u32, u32),
    /// Bytes of a JSON file, which may be one long line.
    Bytes(u32, u32),
}

impl Default for At {
    fn default() -> Self {
        Self::Lines(1, 1)
    }
}

impl At {
    fn extent(self, b: &Builder, process: ProcessId) -> Option<Extent> {
        match self {
            Self::Lines(from, to) => b.piece(process, from, to),
            Self::Bytes(from, to) => Some(Extent {
                from,
                to,
                exact: false,
            }),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Column {
    name: String,
    source: Option<String>,
    /// DAX of a calculated column.
    dax: Option<String>,
    sort_by: Option<String>,
    line: u32,
    at: At,
}

#[derive(Clone, Debug)]
enum SourceKind {
    Entity {
        schema: Option<String>,
        table: String,
        expression: Option<String>,
    },
    M(String),
    Dax(String),
    Other(String),
}

#[derive(Clone, Debug)]
struct Partition {
    source: SourceKind,
    line: u32,
    at: At,
}

/// A named piece of DAX or M.
#[derive(Clone, Debug)]
struct Named {
    name: String,
    text: String,
    path: String,
    line: u32,
    at: At,
}

/// Rows of a role, or the columns it hides.
#[derive(Clone, Debug)]
struct Rule {
    role: String,
    table: String,
    filter: String,
    hidden: Vec<(String, u32)>,
    path: String,
    line: u32,
    at: At,
}

#[derive(Clone, Debug)]
struct Join {
    /// `(table, column)`, from then to.
    ends: [(String, String); 2],
    path: String,
    line: u32,
    at: At,
}

#[derive(Clone, Debug, Default)]
struct Table {
    name: String,
    path: String,
    line: u32,
    columns: Vec<Column>,
    /// Measures and calculation items.
    measures: Vec<Named>,
    partitions: Vec<Partition>,
    /// `hierarchy` → `level` → column.
    levels: BTreeMap<(String, String), String>,
}

#[derive(Default)]
struct Model {
    tables: Vec<Table>,
    expressions: Vec<Named>,
    functions: Vec<Named>,
    rules: Vec<Rule>,
    joins: Vec<Join>,
}

/// `Orders.CustomerId` or `'My Orders'.'Customer ID'`.
fn end_of(text: &str) -> Option<(String, String)> {
    let mut quoted = false;
    let at = text.char_indices().find_map(|(i, c)| {
        quoted ^= c == '\'';
        (c == '.' && !quoted).then_some(i)
    })?;
    Some((unquote(&text[..at]), unquote(&text[at + 1..])))
}

fn rules_of(role: &Obj, path: &str, out: &mut Vec<Rule>) {
    for t in role.children.iter().filter(|c| c.kw == "tablePermission") {
        out.push(Rule {
            role: role.name.clone(),
            table: t.name.clone(),
            filter: t.value.trim().to_string(),
            hidden: t
                .children
                .iter()
                .filter(|c| c.kw == "columnPermission")
                .map(|c| (c.name.clone(), c.line))
                .collect(),
            path: path.to_string(),
            line: t.line,
            at: t.at(),
        });
    }
}

/// DAX a measure carries besides its own: how it is formatted, what its
/// drill-through shows, and its KPI. It fails with any of them.
const MEASURE_EXTRAS: &[&str] = &[
    "formatStringDefinition",
    "detailRowsDefinition",
    "targetExpression",
    "statusExpression",
    "trendExpression",
];

fn measure_dax(m: &Obj) -> String {
    let mut out = m.value.clone();
    let kpi = m.child("kpi").map_or(&[][..], |k| &k.children[..]);
    for c in m.children.iter().chain(kpi) {
        if MEASURE_EXTRAS.contains(&c.kw.as_str()) {
            out.push('\n');
            out.push_str(&c.value);
        }
    }
    out
}

fn table_of(o: &Obj, path: &str) -> Table {
    let mut t = Table {
        name: o.name.clone(),
        path: path.to_string(),
        line: o.line,
        ..Table::default()
    };
    let policy = o
        .child("refreshPolicy")
        .and_then(|p| p.child("sourceExpression"))
        .map(|s| (s.value.clone(), s.value_line, s.end));
    let mut children: Vec<&Obj> = o.children.iter().collect();
    if let Some(g) = o.child("calculationGroup") {
        children.extend(&g.children);
    }
    for c in children {
        match c.kw.as_str() {
            "column" => t.columns.push(Column {
                name: c.name.clone(),
                source: c.text("sourceColumn"),
                dax: (!c.value.trim().is_empty()).then(|| c.value.clone()),
                sort_by: c.text("sortByColumn"),
                line: c.line,
                at: c.at(),
            }),
            "measure" | "calculationItem" => {
                t.measures.push(Named {
                    name: c.name.clone(),
                    text: measure_dax(c),
                    path: path.to_string(),
                    line: c.value_line,
                    at: c.at(),
                });
            }
            "hierarchy" => {
                for l in c.children.iter().filter(|l| l.kw == "level") {
                    if let Some(col) = l.text("column") {
                        t.levels
                            .insert((c.name.to_lowercase(), l.name.to_lowercase()), col);
                    }
                }
            }
            "partition" => {
                let source = c.child("source");
                let (value, line) =
                    source.map_or((String::new(), c.line), |s| (s.value.clone(), s.value_line));
                let kind = c.value.trim();
                let source = match kind {
                    "entity" => SourceKind::Entity {
                        schema: source.and_then(|s| s.text("schemaName")),
                        table: source
                            .and_then(|s| s.text("entityName"))
                            .unwrap_or_default(),
                        expression: source.and_then(|s| s.text("expressionSource")),
                    },
                    "m" => SourceKind::M(value),
                    "calculated" => SourceKind::Dax(value),
                    "policyRange" => match &policy {
                        Some((m, line, end)) => {
                            t.partitions.push(Partition {
                                source: SourceKind::M(m.clone()),
                                line: *line,
                                at: At::Lines(*line, *end),
                            });
                            continue;
                        }
                        None => SourceKind::Other(kind.to_string()),
                    },
                    // A calculation group's partition holds no data.
                    "calculationGroup" => continue,
                    other => SourceKind::Other(other.to_string()),
                };
                t.partitions.push(Partition {
                    source,
                    line,
                    at: At::Lines(line.min(c.line), c.end),
                });
            }
            _ => {}
        }
    }
    t
}

/// A `model.bim` text field: a string or an array of lines.
fn bim_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Reads a `model.bim`. Returns `false` when the text is not JSON.
fn bim(path: &str, text: &str, spans: &Spans, out: &mut Model) -> bool {
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let (model, top) = match root.get("model") {
        Some(m) => (m, "/model"),
        None => (&root, ""),
    };
    let breaks: Vec<u32> = text
        .bytes()
        .enumerate()
        .filter(|(_, b)| *b == b'\n')
        .map(|(i, _)| i as u32)
        .collect();
    let place = |pointer: &str| {
        let r = spans.get(pointer).unwrap_or(0..text.len() as u32);
        let line = breaks.partition_point(|b| *b < r.start) as u32 + 1;
        (line, At::Bytes(r.start, r.end))
    };
    let list = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let opt = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let named = |v: &Value, pointer: &str, text: String| {
        let (line, at) = place(pointer);
        Named {
            name: opt(v, "name").unwrap_or_default(),
            text,
            path: path.to_string(),
            line,
            at,
        }
    };
    for (kind, to) in [
        ("expressions", &mut out.expressions),
        ("functions", &mut out.functions),
    ] {
        for (i, e) in list(model, kind).iter().enumerate() {
            let text = bim_text(e.get("expression"));
            to.push(named(e, &format!("{top}/{kind}/{i}"), text));
        }
    }
    for (i, r) in list(model, "relationships").iter().enumerate() {
        let (line, at) = place(&format!("{top}/relationships/{i}"));
        let end = |t: &str, c: &str| Some((opt(r, t)?, opt(r, c)?));
        if let (Some(from), Some(to)) = (end("fromTable", "fromColumn"), end("toTable", "toColumn"))
        {
            out.joins.push(Join {
                ends: [from, to],
                path: path.to_string(),
                line,
                at,
            });
        }
    }
    for (i, r) in list(model, "roles").iter().enumerate() {
        for (k, t) in list(r, "tablePermissions").iter().enumerate() {
            let (line, at) = place(&format!("{top}/roles/{i}/tablePermissions/{k}"));
            out.rules.push(Rule {
                role: opt(r, "name").unwrap_or_default(),
                table: opt(t, "name").unwrap_or_default(),
                filter: bim_text(t.get("filterExpression")).trim().to_string(),
                hidden: list(t, "columnPermissions")
                    .iter()
                    .filter_map(|c| Some((opt(c, "name")?, line)))
                    .collect(),
                path: path.to_string(),
                line,
                at,
            });
        }
    }
    for (ti, t) in list(model, "tables").into_iter().enumerate() {
        let here = format!("{top}/tables/{ti}");
        let mut table = Table {
            name: opt(&t, "name").unwrap_or_default(),
            path: path.to_string(),
            line: place(&here).0,
            ..Table::default()
        };
        for (i, c) in list(&t, "columns").into_iter().enumerate() {
            let (line, at) = place(&format!("{here}/columns/{i}"));
            table.columns.push(Column {
                name: opt(&c, "name").unwrap_or_default(),
                source: opt(&c, "sourceColumn"),
                dax: Some(bim_text(c.get("expression"))).filter(|s| !s.is_empty()),
                sort_by: opt(&c, "sortByColumn"),
                line,
                at,
            });
        }
        let group = t.get("calculationGroup").cloned().unwrap_or(Value::Null);
        for (from, kind) in [(&t, "measures"), (&group, "calculationItems")] {
            for (i, m) in list(from, kind).iter().enumerate() {
                let mut dax = bim_text(m.get("expression"));
                for extra in MEASURE_EXTRAS {
                    let own = m
                        .get(*extra)
                        .or_else(|| m.pointer(&format!("/kpi/{extra}")));
                    let own = own.map(|v| v.get("expression").unwrap_or(v));
                    dax.push('\n');
                    dax.push_str(&bim_text(own));
                }
                let pointer = match kind {
                    "measures" => format!("{here}/measures/{i}"),
                    _ => format!("{here}/calculationGroup/calculationItems/{i}"),
                };
                table.measures.push(named(m, &pointer, dax));
            }
        }
        for h in list(&t, "hierarchies") {
            let hname = opt(&h, "name").unwrap_or_default().to_lowercase();
            for l in list(&h, "levels") {
                if let (Some(n), Some(c)) = (opt(&l, "name"), opt(&l, "column")) {
                    table.levels.insert((hname.clone(), n.to_lowercase()), c);
                }
            }
        }
        for (i, p) in list(&t, "partitions").into_iter().enumerate() {
            let s = p.get("source").cloned().unwrap_or(Value::Null);
            let (mut line, mut at) = place(&format!("{here}/partitions/{i}"));
            let expression = bim_text(s.get("expression"));
            let source = match s.get("type").and_then(Value::as_str).unwrap_or("") {
                "entity" => SourceKind::Entity {
                    schema: opt(&s, "schemaName"),
                    table: opt(&s, "entityName").unwrap_or_default(),
                    expression: opt(&s, "expressionSource"),
                },
                "m" => SourceKind::M(expression),
                "calculated" => SourceKind::Dax(expression),
                "policyRange" => {
                    (line, at) = place(&format!("{here}/refreshPolicy/sourceExpression"));
                    SourceKind::M(bim_text(t.pointer("/refreshPolicy/sourceExpression")))
                }
                "calculationGroup" => continue,
                other => SourceKind::Other(other.to_string()),
            };
            table.partitions.push(Partition { source, line, at });
        }
        out.tables.push(table);
    }
    true
}

/// Lines of a TMDL file that name the model's own objects: everything but
/// expressions and what a column or partition is loaded from.
fn own_lines(objects: &[Obj], text: &[&str], out: &mut Vec<(u32, u32)>) {
    for o in objects {
        if !matches!(
            o.kw.as_str(),
            "sourceColumn" | "entityName" | "query" | "description"
        ) {
            let line = text.get(o.line as usize - 1).copied().unwrap_or("");
            // After a `=` comes code.
            let name = line.find(o.name.as_str()).map_or(0, |i| i + o.name.len());
            let to = line[name..].find('=').map_or(line.len(), |i| name + i);
            out.push((o.line, to as u32));
        }
        own_lines(&o.children, text, out);
    }
}

/// The same for a `model.bim`: pointers of the strings that name objects.
fn own_strings(v: &Value, pointer: &str, out: &mut Vec<String>, depth: usize) {
    const CODE: &[&str] = &[
        "expression",
        "sourceExpression",
        "sourceColumn",
        "entityName",
        "filterExpression",
        "targetExpression",
        "statusExpression",
        "trendExpression",
        "query",
        "description",
    ];
    if depth > 64 {
        return;
    }
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                if !CODE.contains(&k.as_str()) {
                    let k = k.replace('~', "~0").replace('/', "~1");
                    own_strings(v, &format!("{pointer}/{k}"), out, depth + 1);
                }
            }
        }
        Value::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                own_strings(v, &format!("{pointer}/{i}"), out, depth + 1);
            }
        }
        Value::String(_) => out.push(pointer.to_string()),
        _ => {}
    }
}

/// Marks where a model names its own tables, columns and measures. Such a
/// name says nothing about the table the model reads.
fn own_names(b: &mut Builder, key: &ResourceKey, def: &DecodedDefinition, model: &Model) {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for t in &model.tables {
        names.insert(t.name.to_lowercase());
        names.extend(t.columns.iter().map(|c| c.name.to_lowercase()));
        names.extend(t.measures.iter().map(|m| m.name.to_lowercase()));
        for (h, l) in t.levels.keys() {
            names.extend([h.clone(), l.clone()]);
        }
    }
    let texts = &mut b.graph.texts;
    let names = texts.own(names);
    for part in &def.parts {
        let (Some(text), Some(source)) = (part.text.as_deref(), texts.find_source(key, &part.path))
        else {
            continue;
        };
        let lower = part.path.to_lowercase();
        let whole = lower.ends_with("diagramlayout.json")
            || ["/cultures/", "/perspectives/"]
                .iter()
                .any(|d| format!("/{lower}").contains(d));
        if whole {
            texts.own_in(source, 0..text.len() as u32 + 1, names);
        } else if lower.ends_with(".tmdl") {
            let lines: Vec<&str> = text.split('\n').collect();
            let mut own = Vec::new();
            own_lines(&tmdl(text), &lines, &mut own);
            for (line, to) in own {
                let from = texts.sources[source as usize].line(line).start;
                texts.own_in(source, from..from + to, names);
            }
        } else if lower.ends_with(".bim")
            && let Ok(v) = serde_json::from_str::<Value>(text)
        {
            let spans = Spans::of(text);
            let mut own = Vec::new();
            own_strings(&v, "", &mut own, 0);
            for r in own.iter().filter_map(|p| spans.get(p)) {
                texts.own_in(source, r, names);
            }
        }
    }
}

/// Records a part that could not be parsed.
fn unparsed(b: &mut Builder, key: &ResourceKey, kind: ProcessKind, path: &str, text: &str) {
    let p = process(b, key, kind, path, path, 1, None);
    let gap = Gap::new(UnknownReason::NotParsed, path, 1);
    if let Some(at) = b.gap(p, &gap, text) {
        let last = text.lines().count() as u32 + 1;
        b.cover(p, at, 1, last);
    }
}

// ---- DAX -----------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DaxRef {
    /// `'Table'[Name]`
    Qualified(String, String, Usage),
    /// `[Name]`
    Bare(String, Usage),
    /// A name that may be a whole table.
    Table(String),
}

/// The columns, measures and tables an expression names, and the text
/// literals in it (names it may give to columns of its own).
/// Words that can stand right before a bare `[column]`.
const DAX_WORDS: &[&str] = &[
    "return", "var", "in", "not", "and", "or", "evaluate", "define", "by", "asc", "desc", "at",
];

fn dax(text: &str) -> (BTreeSet<DaxRef>, BTreeSet<String>) {
    let c: Vec<char> = text.chars().collect();
    let mut refs = BTreeSet::new();
    let mut literals = BTreeSet::new();
    let mut calls: Vec<String> = Vec::new();
    // A table name read just before a `[`.
    let mut table: Option<String> = None;
    let mut i = 0;
    let flush = |table: &mut Option<String>, refs: &mut BTreeSet<DaxRef>| {
        if let Some(t) = table.take() {
            refs.insert(DaxRef::Table(t));
        }
    };
    while i < c.len() {
        let two = c.get(i + 1).copied();
        match c[i] {
            '/' if two == Some('/') => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            '-' if two == Some('-') => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            '/' if two == Some('*') => {
                i += 2;
                while i < c.len() && !(c[i] == '*' && c.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
            }
            q @ ('"' | '\'') => {
                flush(&mut table, &mut refs);
                let mut s = String::new();
                i += 1;
                while i < c.len() {
                    if c[i] == q {
                        if c.get(i + 1) == Some(&q) {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    s.push(c[i]);
                    i += 1;
                }
                i += 1;
                if q == '"' {
                    literals.insert(s.to_lowercase());
                } else {
                    table = Some(s);
                }
            }
            '[' => {
                let mut s = String::new();
                i += 1;
                while i < c.len() {
                    if c[i] == ']' {
                        if c.get(i + 1) == Some(&']') {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    s.push(c[i]);
                    i += 1;
                }
                i += 1;
                let usage = match calls.last() {
                    Some(f)
                        if is_aggregate(f)
                            || ["average", "distinctcount"].contains(&f.as_str()) =>
                    {
                        Usage::Aggregation
                    }
                    _ => Usage::Transformation,
                };
                refs.insert(match table.take() {
                    Some(t) => DaxRef::Qualified(t, s, usage),
                    None => DaxRef::Bare(s, usage),
                });
            }
            // `[Date].[Year]`: a level of the date column's own hierarchy.
            '.' if two == Some('[') && i > 0 && c[i - 1] == ']' => {
                while i < c.len() && c[i] != ']' {
                    i += 1;
                }
                i += 1;
            }
            '(' => {
                calls.push(table.take().unwrap_or_default().to_lowercase());
                i += 1;
            }
            ')' => {
                flush(&mut table, &mut refs);
                calls.pop();
                i += 1;
            }
            ch if ch.is_alphabetic() || ch == '_' => {
                flush(&mut table, &mut refs);
                let from = i;
                while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '.') {
                    i += 1;
                }
                let word: String = c[from..i].iter().collect();
                // `RETURN [Region]`: a word of the language, not a table.
                if !DAX_WORDS.contains(&word.to_lowercase().as_str()) {
                    table = Some(word);
                }
            }
            ch if ch.is_whitespace() => i += 1,
            _ => {
                flush(&mut table, &mut refs);
                i += 1;
            }
        }
    }
    flush(&mut table, &mut refs);
    (refs, literals)
}

/// The names a DAX expression can mean inside one model.
struct Names {
    model: ResourceKey,
    tables: HashMap<String, DatasetId>,
    columns: HashMap<(String, String), NodeId>,
    measures: HashMap<String, Vec<NodeId>>,
}

struct Home<'h> {
    process: ProcessId,
    line: u32,
    /// The table a bare `[column]` belongs to in row context.
    table: Option<&'h str>,
}

impl Names {
    /// Resolves every reference of `text` into one value.
    fn read(&self, b: &mut Builder, text: &str, home: &Home<'_>) -> Field {
        let (refs, literals) = dax(text);
        let code = text.to_lowercase();
        let mut out = Field {
            text: shorten(text),
            ..Field::default()
        };
        for r in refs {
            match r {
                DaxRef::Table(t) => {
                    if let Some(id) = self.tables.get(&t.to_lowercase()) {
                        b.saw(home.process, &t, home.line, Site::All);
                        let rows = b.rows(*id);
                        out.origins.entry(rows).or_insert(Usage::Filter);
                    }
                }
                DaxRef::Qualified(t, name, usage) => {
                    let key = (t.to_lowercase(), name.to_lowercase());
                    let hit = self.columns.get(&key).copied().or_else(|| {
                        self.measures
                            .get(&key.1)
                            .and_then(|m| (m.len() == 1).then(|| m[0]))
                    });
                    match hit {
                        Some(n) => {
                            b.saw(home.process, &t, home.line, Site::All);
                            Self::take(b, &mut out, n, usage, home);
                        }
                        None => {
                            out.gaps.insert(Gap::new(
                                UnknownReason::ColumnNotFound,
                                format!("{t}[{name}]"),
                                home.line,
                            ));
                        }
                    }
                }
                DaxRef::Bare(name, usage) => {
                    // `ADDCOLUMNS(…, "Rate", …)` names a column of its own,
                    // and some functions name theirs [Date] or [Value].
                    let lower = name.to_lowercase();
                    let made = literals.contains(&lower)
                        || match lower.as_str() {
                            "date" => code.contains("calendar"),
                            "value" => code.contains("generateseries") || code.contains('{'),
                            _ => false,
                        };
                    self.bare(b, &name, usage, made, home, &mut out);
                }
            }
        }
        out
    }

    fn take(b: &mut Builder, out: &mut Field, n: NodeId, usage: Usage, home: &Home<'_>) {
        let name = b.graph.nodes[n as usize].name.clone();
        b.saw(home.process, &name, home.line, Site::All);
        b.column_use(n, home.process, home.line, false);
        super::relation::add_origin(&mut out.origins, n, usage);
    }

    fn bare(
        &self,
        b: &mut Builder,
        name: &str,
        usage: Usage,
        made: bool,
        home: &Home<'_>,
        out: &mut Field,
    ) {
        let lower = name.to_lowercase();
        if let Some([one]) = self.measures.get(&lower).map(Vec::as_slice) {
            Self::take(b, out, *one, usage, home);
            return;
        }
        if let Some(n) = home
            .table
            .and_then(|t| self.columns.get(&(t.to_lowercase(), lower.clone())))
        {
            Self::take(b, out, *n, usage, home);
            return;
        }
        let hits: Vec<NodeId> = self
            .columns
            .iter()
            .filter(|((_, c), _)| *c == lower)
            .map(|(_, n)| *n)
            .collect();
        match hits.as_slice() {
            [one] if !made => Self::take(b, out, *one, usage, home),
            [] if made => b.saw(home.process, name, home.line, Site::All),
            [] => {
                out.gaps.insert(Gap::new(
                    UnknownReason::ColumnNotFound,
                    format!("[{name}]"),
                    home.line,
                ));
            }
            many => {
                let mut gap = Gap::new(UnknownReason::Ambiguous, format!("[{name}]"), home.line);
                gap.candidates = many.to_vec();
                gap.candidates.sort_unstable();
                out.gaps.insert(gap);
            }
        }
    }
}

/// Links a value to a node that is not a plain column.
fn write_node(
    b: &mut Builder,
    to: NodeId,
    field: &Field,
    process: ProcessId,
    line: u32,
    evidence: Evidence,
) {
    for (from, usage) in &field.origins {
        b.edge(Edge {
            from: *from,
            to,
            usage: *usage,
            evidence,
            process,
            line,
            expression: field.text.clone(),
        });
    }
    for gap in &field.gaps {
        b.gap(process, gap, &field.text);
    }
}

pub fn read_model(
    b: &mut Builder,
    key: &ResourceKey,
    def: &DecodedDefinition,
    routines: &Routines,
) {
    let mut model = Model::default();
    for part in &def.parts {
        let Some(text) = part.text.as_deref() else {
            continue;
        };
        let path = &part.path;
        let lower = path.to_lowercase();
        if lower.ends_with(".bim") {
            if !bim(path, text, &Spans::of(text), &mut model) {
                unparsed(b, key, ProcessKind::ModelTable, path, text);
            }
        } else if lower.ends_with(".tmdl") {
            for o in tmdl(text) {
                let named = |o: &Obj| Named {
                    name: o.name.clone(),
                    text: o.value.clone(),
                    path: path.clone(),
                    line: o.value_line,
                    at: o.at(),
                };
                match o.kw.as_str() {
                    "table" => model.tables.push(table_of(&o, path)),
                    "expression" => model.expressions.push(named(&o)),
                    "function" => model.functions.push(named(&o)),
                    "role" => rules_of(&o, path, &mut model.rules),
                    "relationship" => {
                        let end = |kw: &str| o.child(kw).and_then(|c| end_of(&c.value));
                        if let (Some(from), Some(to)) = (end("fromColumn"), end("toColumn")) {
                            model.joins.push(Join {
                                ends: [from, to],
                                path: path.clone(),
                                line: o.line,
                                at: o.at(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    own_names(b, key, def, &model);
    let mut expressions = Expressions::default();
    for e in &model.expressions {
        let p = process(
            b,
            key,
            ProcessKind::ModelTable,
            &e.name,
            &e.path,
            e.line,
            None,
        );
        let mut extent = e.at.extent(b, p);
        if let (Some(x), At::Lines(..)) = (&mut extent, e.at) {
            x.exact = true;
        }
        expressions.add(&e.name, &e.text, p, e.line.saturating_sub(1), extent);
    }

    // Names first, so DAX can refer forwards.
    let mut names = Names {
        model: key.clone(),
        tables: HashMap::new(),
        columns: HashMap::new(),
        measures: HashMap::new(),
    };
    for t in &model.tables {
        let id = b.dataset(
            Place::Item(key.clone()),
            "",
            &t.name,
            DatasetKind::ModelTable,
        );
        let lower = t.name.to_lowercase();
        names.tables.insert(lower.clone(), id);
        let list: Vec<String> = t.columns.iter().map(|c| c.name.clone()).collect();
        b.set_known(id, &list);
        for c in &t.columns {
            let n = b.column(id, &c.name);
            names
                .columns
                .insert((lower.clone(), c.name.to_lowercase()), n);
        }
        for m in &t.measures {
            let n = b.node(id, NodeKind::Measure, &m.name);
            let all = names.measures.entry(m.name.to_lowercase()).or_default();
            all.push(n);
        }
    }

    for f in &model.functions {
        let p = process(
            b,
            key,
            ProcessKind::Function,
            &f.name,
            &f.path,
            f.line,
            None,
        );
        let subject = format!("function {}", f.name);
        let gap = Gap::new(UnknownReason::NotFollowed, subject, f.line);
        let extent = f.at.extent(b, p);
        b.within(extent, |b| b.gap(p, &gap, &f.text));
    }
    for t in &model.tables {
        read_table(b, key, t, &names, &expressions, routines);
    }

    for join in &model.joins {
        let [(from_table, from_column), (to_table, to_column)] = &join.ends;
        let label = format!("{to_table}[{to_column}]");
        let p = process(
            b,
            key,
            ProcessKind::Relationship,
            &format!("{from_table}[{from_column}] \u{2192} {label}"),
            &join.path,
            join.line,
            None,
        );
        let Some(owner) = names.tables.get(&from_table.to_lowercase()).copied() else {
            continue;
        };
        let to = b.node(owner, NodeKind::Relationship, &label);
        let mut f = Field::default();
        for (t, c) in &join.ends {
            match names.columns.get(&(t.to_lowercase(), c.to_lowercase())) {
                Some(n) => {
                    b.column_use(*n, p, join.line, false);
                    f.origins.insert(*n, Usage::Join);
                }
                None => {
                    f.gaps.insert(Gap::new(
                        UnknownReason::ColumnNotFound,
                        format!("{t}[{c}]"),
                        join.line,
                    ));
                }
            }
        }
        let extent = join.at.extent(b, p);
        b.within(extent, |b| {
            write_node(b, to, &f, p, join.line, Evidence::Declared);
        });
    }
    for rule in &model.rules {
        security(b, &names, rule);
    }
}

/// A role that filters a table's rows or hides columns of it.
fn security(b: &mut Builder, names: &Names, rule: &Rule) {
    let Some(ds) = names.tables.get(&rule.table.to_lowercase()).copied() else {
        return;
    };
    if rule.filter.is_empty() && rule.hidden.is_empty() {
        return;
    }
    let p = process(
        b,
        &names.model,
        ProcessKind::SecurityRule,
        &format!("{} on {}", rule.role, rule.table),
        &rule.path,
        rule.line,
        None,
    );
    let to = b.node(ds, NodeKind::SecurityRule, &rule.role);
    let home = Home {
        process: p,
        line: rule.line,
        table: Some(&rule.table),
    };
    let extent = rule.at.extent(b, p);
    b.within(extent, |b| {
        let mut f = names.read(b, &rule.filter, &home);
        for (column, line) in &rule.hidden {
            let hit = (rule.table.to_lowercase(), column.to_lowercase());
            match names.columns.get(&hit) {
                Some(n) => {
                    b.column_use(*n, p, *line, false);
                    f.origins.insert(*n, Usage::Filter);
                }
                None => {
                    f.gaps.insert(Gap::new(
                        UnknownReason::ColumnNotFound,
                        format!("{}[{column}]", rule.table),
                        *line,
                    ));
                }
            }
        }
        for u in f.origins.values_mut() {
            *u = Usage::Filter;
        }
        write_node(b, to, &f, p, rule.line, Evidence::Parsed);
    });
}

fn process(
    b: &mut Builder,
    key: &ResourceKey,
    kind: ProcessKind,
    name: &str,
    path: &str,
    line: u32,
    defines: Option<DatasetId>,
) -> ProcessId {
    b.process(Process {
        item: Some(key.clone()),
        kind,
        name: name.to_string(),
        path: path.to_string(),
        line,
        defines,
    })
}

fn read_table(
    b: &mut Builder,
    key: &ResourceKey,
    t: &Table,
    names: &Names,
    expressions: &Expressions,
    routines: &Routines,
) {
    let Some(ds) = names.tables.get(&t.name.to_lowercase()).copied() else {
        return;
    };
    let p = process(
        b,
        key,
        ProcessKind::ModelTable,
        &t.name,
        &t.path,
        t.line,
        Some(ds),
    );
    let reads: Vec<Option<Extent>> = t
        .partitions
        .iter()
        .map(|part| {
            // Lines inside a TMDL partition are lines of the file.
            let mut e = part.at.extent(b, p);
            if let (Some(e), At::Lines(..)) = (&mut e, part.at) {
                e.exact = matches!(part.source, SourceKind::M(_));
            }
            e
        })
        .collect();
    for (part, extent) in t.partitions.iter().zip(reads) {
        b.extent = extent;
        let (rel, evidence) = match &part.source {
            SourceKind::Entity {
                schema,
                table,
                expression,
            } => {
                let place = expression
                    .as_ref()
                    .and_then(|e| expressions.place(b, e, &key.workspace_id, p, routines));
                match place {
                    Some(place) if !table.is_empty() => {
                        let own = matches!(&place, Place::Item(k)
                            if b.item_type(k) == Some(&ItemType::Dataflow));
                        let schema = match schema {
                            Some(s) => s.as_str(),
                            None if own => "",
                            None => "dbo",
                        };
                        let id = b.dataset(place, schema, table, DatasetKind::Table);
                        b.touch(p, id, part.line);
                        b.saw(p, table, part.line, Site::All);
                        (Relation::table(b, id), Evidence::Declared)
                    }
                    _ => {
                        let subject = format!(
                            "{table} ({})",
                            expression.as_deref().unwrap_or("no expression source")
                        );
                        (
                            Relation::opaque(UnknownReason::OutsideSource, subject, part.line),
                            Evidence::Declared,
                        )
                    }
                }
            }
            SourceKind::M(text) => (
                expressions.table(
                    b,
                    text,
                    &key.workspace_id,
                    p,
                    routines,
                    part.line.saturating_sub(1),
                ),
                Evidence::Parsed,
            ),
            SourceKind::Dax(text) => {
                calculated_table(b, t, ds, p, text, part.line, names);
                b.extent = None;
                continue;
            }
            SourceKind::Other(kind) => (
                Relation::opaque(
                    UnknownReason::NotFollowed,
                    format!("partition source {kind}"),
                    part.line,
                ),
                Evidence::Declared,
            ),
        };
        let w = |line| Write {
            target: ds,
            process: p,
            evidence,
            line,
        };
        // One gap for the table says it; repeating it per column does not.
        if let Some(gap) = &rel.opaque
            && rel.fields.is_empty()
        {
            let words: Vec<&str> = t
                .columns
                .iter()
                .filter_map(|c| c.source.as_deref())
                .collect();
            if let Some(at) = b.gap_into(p, gap, &quoted(&words), Some(ds)) {
                // It speaks for what each column is loaded from as well.
                if let Some(source) = b.source(p) {
                    for c in &t.columns {
                        if let Some(e) = c.at.extent(b, p) {
                            b.graph.texts.cover(source, e.from..e.to, at);
                        }
                    }
                }
            }
            b.extent = None;
            continue;
        }
        for c in &t.columns {
            let Some(source) = &c.source else { continue };
            b.extent = c.at.extent(b, p);
            let site = UseSite {
                process: p,
                line: c.line,
                site: Site::All,
                record: true,
            };
            let found = find_in(b, &rel, source, site);
            let f = resolved(found, source, c.line);
            b.write_field(w(c.line), &c.name, &f);
        }
        b.extent = extent;
        b.write_rows(w(part.line), &rel);
        b.extent = None;
    }
    for c in &t.columns {
        if let Some(text) = &c.dax {
            let p = process(
                b,
                key,
                ProcessKind::CalculatedColumn,
                &format!("{}[{}]", t.name, c.name),
                &t.path,
                c.line,
                None,
            );
            let home = Home {
                process: p,
                line: c.line,
                table: Some(&t.name),
            };
            let to = b.column(ds, &c.name);
            let extent = c.at.extent(b, p);
            b.within(extent, |b| {
                let f = names.read(b, text, &home);
                write_node(b, to, &f, p, c.line, Evidence::Parsed);
            });
        }
        if let Some(by) = &c.sort_by
            && let Some(from) = names
                .columns
                .get(&(t.name.to_lowercase(), by.to_lowercase()))
                .copied()
        {
            let to = b.column(ds, &c.name);
            b.column_use(from, p, c.line, false);
            b.edge(Edge {
                from,
                to,
                usage: Usage::Sort,
                evidence: Evidence::Declared,
                process: p,
                line: c.line,
                expression: String::new(),
            });
        }
    }
    // A hierarchy level shows its column under another name; reports bind to
    // the level.
    for ((hierarchy, level), column) in &t.levels {
        if let Some(from) = names
            .columns
            .get(&(t.name.to_lowercase(), column.to_lowercase()))
            .copied()
        {
            let to = b.node(
                ds,
                NodeKind::Column,
                &format!("{hierarchy} \u{203a} {level}"),
            );
            b.column_use(from, p, t.line, false);
            b.edge(Edge {
                from,
                to,
                usage: Usage::Identity,
                evidence: Evidence::Declared,
                process: p,
                line: t.line,
                expression: String::new(),
            });
        }
    }
    for m in &t.measures {
        let p = process(
            b,
            key,
            ProcessKind::Measure,
            &format!("{}[{}]", t.name, m.name),
            &m.path,
            m.line,
            None,
        );
        let home = Home {
            process: p,
            line: m.line,
            table: None,
        };
        let to = b.node(ds, NodeKind::Measure, &m.name);
        let extent = m.at.extent(b, p);
        b.within(extent, |b| {
            let f = names.read(b, &m.text, &home);
            write_node(b, to, &f, p, m.line, Evidence::Parsed);
        });
    }
}

/// Names in quotes, so that one with a space in it stays one name.
fn quoted<S: AsRef<str>>(names: &[S]) -> String {
    names
        .iter()
        .map(|n| format!("[{}]", n.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A calculated table: its columns say where they come from only when they
/// keep the source column's own name (`sourceColumn: Sales[Region]`).
fn calculated_table(
    b: &mut Builder,
    t: &Table,
    ds: DatasetId,
    process: ProcessId,
    text: &str,
    line: u32,
    names: &Names,
) {
    let home = Home {
        process,
        line,
        table: None,
    };
    let all = names.read(b, text, &home);
    for gap in &all.gaps {
        b.gap_into(process, gap, text, Some(ds));
    }
    for c in &t.columns {
        let Some(source) = &c.source else { continue };
        let (refs, _) = dax(source);
        b.extent = c.at.extent(b, process);
        for r in &refs {
            // `Sales[Region]` is that column when it is found; `[Region]` is
            // a name the table's own expression gives.
            match r {
                DaxRef::Bare(n, _) => b.saw(process, n, c.line, Site::All),
                DaxRef::Qualified(t, n, _)
                    if names
                        .columns
                        .contains_key(&(t.to_lowercase(), n.to_lowercase())) =>
                {
                    b.saw(process, t, c.line, Site::All);
                    b.saw(process, n, c.line, Site::All);
                }
                _ => {}
            }
        }
        let hit = refs.iter().find_map(|r| match r {
            DaxRef::Qualified(t, n, _) => names
                .columns
                .get(&(t.to_lowercase(), n.to_lowercase()))
                .copied(),
            _ => None,
        });
        let mut f = Field::default();
        match hit {
            Some(n) => {
                f.origins.insert(n, Usage::Identity);
            }
            None if all.origins.is_empty() => continue,
            None => {
                let mut gap = Gap::new(
                    UnknownReason::NotFollowed,
                    format!("{}[{}]", t.name, c.name),
                    line,
                );
                gap.candidates = all.origins.keys().copied().collect();
                f.gaps.insert(gap);
            }
        }
        b.write_field(
            Write {
                target: ds,
                process,
                evidence: Evidence::Declared,
                line,
            },
            &c.name,
            &f,
        );
    }
}

// ---- reports -------------------------------------------------------------

/// The semantic model a report is bound to.
fn model_of(
    b: &Builder,
    key: &ResourceKey,
    def: &DecodedDefinition,
) -> Result<ResourceKey, String> {
    let v: Value = def
        .parts
        .iter()
        .find(|p| p.path.ends_with("definition.pbir"))
        .and_then(|p| p.text.as_deref())
        .and_then(|t| serde_json::from_str(t).ok())
        .ok_or("definition.pbir")?;
    if let Some(path) = v
        .pointer("/datasetReference/byPath/path")
        .and_then(Value::as_str)
    {
        let name = path.rsplit('/').next().unwrap_or(path);
        let name = name.strip_suffix(".SemanticModel").unwrap_or(name);
        return b
            .item_by_name_and_type(&key.workspace_id, name, &ItemType::SemanticModel)
            .ok_or_else(|| path.to_string());
    }
    let c = v
        .pointer("/datasetReference/byConnection")
        .ok_or("datasetReference")?;
    let text = c
        .get("connectionString")
        .and_then(Value::as_str)
        .unwrap_or("");
    let setting = |names: &[&str]| {
        text.split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| names.contains(&k.trim().to_lowercase().as_str()))
            .map(|(_, v)| v.trim().trim_matches('"').to_string())
    };
    let id = setting(&["semanticmodelid"]).or_else(|| {
        c.get("pbiModelDatabaseName")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    if let Some(id) = id {
        return b.item_by_id(&id).ok_or(id);
    }
    // The address people type: a workspace and a model, both by name.
    let name = setting(&["initial catalog", "catalog"]).ok_or("semanticmodelid")?;
    let workspace = setting(&["data source"])
        .and_then(|s| s.rsplit_once('/').map(|(_, w)| w.replace("%20", " ")))
        .and_then(|w| b.workspace_by_name(&w));
    workspace
        .and_then(|w| b.item_by_name_and_type(&w, &name, &ItemType::SemanticModel))
        .ok_or(name)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Bound {
    Field(String, String),
    /// `(table, hierarchy, level)`
    Level(String, String, String),
}

fn aliases(v: &Value, out: &mut BTreeMap<String, String>, depth: usize) {
    if depth > 64 {
        return;
    }
    match v {
        Value::Object(m) => {
            for f in m
                .get("From")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let (Some(n), Some(e)) = (
                    f.get("Name").and_then(Value::as_str),
                    f.get("Entity").and_then(Value::as_str),
                ) {
                    out.insert(n.into(), e.into());
                }
            }
            m.values().for_each(|v| aliases(v, out, depth + 1));
        }
        Value::Array(a) => a.iter().for_each(|v| aliases(v, out, depth + 1)),
        _ => {}
    }
}

fn entity(v: &Value, names: &BTreeMap<String, String>) -> Option<String> {
    let r = v.pointer("/Expression/SourceRef")?;
    if let Some(e) = r.get("Entity").and_then(Value::as_str) {
        return Some(e.into());
    }
    let s = r.get("Source").and_then(Value::as_str)?;
    Some(names.get(s).cloned().unwrap_or_else(|| s.to_string()))
}

/// Every field a piece of report JSON binds: wells, filters, sorts, tooltips
/// and conditional formatting all use the same shapes.
fn bound(v: &Value, names: &BTreeMap<String, String>, out: &mut BTreeSet<Bound>, depth: usize) {
    if depth > 64 {
        return;
    }
    match v {
        Value::Object(m) => {
            for k in ["Column", "Measure"] {
                if let Some(c) = m.get(k)
                    && let (Some(t), Some(n)) =
                        (entity(c, names), c.get("Property").and_then(Value::as_str))
                {
                    out.insert(Bound::Field(t, n.into()));
                }
            }
            // A date column's automatic hierarchy.
            if let Some(p) = m.get("PropertyVariationSource")
                && let (Some(t), Some(n)) =
                    (entity(p, names), p.get("Property").and_then(Value::as_str))
            {
                out.insert(Bound::Field(t, n.into()));
            }
            if let Some(l) = m.get("HierarchyLevel")
                && let Some(h) = l.pointer("/Expression/Hierarchy")
                && let (Some(t), Some(hn), Some(ln)) = (
                    entity(h, names),
                    h.get("Hierarchy").and_then(Value::as_str),
                    l.get("Level").and_then(Value::as_str),
                )
            {
                out.insert(Bound::Level(t, hn.into(), ln.into()));
            }
            for v in m.values() {
                bound(v, names, out, depth + 1);
            }
        }
        Value::Array(a) => a.iter().for_each(|v| bound(v, names, out, depth + 1)),
        // Legacy reports hold JSON inside strings.
        Value::String(s) if s.starts_with(['{', '[']) => {
            if let Ok(inner) = serde_json::from_str::<Value>(s) {
                let mut names = names.clone();
                aliases(&inner, &mut names, 0);
                bound(&inner, &names, out, depth + 1);
            }
        }
        _ => {}
    }
}

struct Visual<'v> {
    name: String,
    path: &'v str,
    /// Where it is in the file, when it can be told; else the first line.
    line: u32,
    /// The file, when it holds nothing but this visual or page.
    alone: Option<&'v str>,
    /// The bytes that hold it in a file of many.
    at: Option<At>,
    fields: BTreeSet<Bound>,
}

impl Visual<'_> {
    /// The line that names `field`.
    fn line_of(&self, field: &str) -> u32 {
        let quoted = Value::from(field).to_string();
        self.alone
            .and_then(|text| text.lines().position(|l| l.contains(&quoted)))
            .map_or(self.line, |i| i as u32 + 1)
    }
}

fn fields_of(v: &Value) -> BTreeSet<Bound> {
    let mut names = BTreeMap::new();
    aliases(v, &mut names, 0);
    let mut out = BTreeSet::new();
    bound(v, &names, &mut out, 0);
    out
}

fn visuals(def: &DecodedDefinition) -> Vec<Visual<'_>> {
    let mut out = Vec::new();
    let parsed: Vec<(&str, &str, Value)> = def
        .parts
        .iter()
        .filter(|p| p.path.to_lowercase().ends_with(".json"))
        .filter_map(|p| {
            let text = p.text.as_deref()?;
            Some((p.path.as_str(), text, serde_json::from_str(text).ok()?))
        })
        .collect();
    let text = |v: &Value, p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_string);
    let page_of = |path: &str| {
        let mut parts = path.split('/').skip_while(|s| *s != "pages");
        parts.nth(1).unwrap_or("").to_string()
    };
    let pages: HashMap<String, String> = parsed
        .iter()
        .filter(|(p, _, _)| p.ends_with("/page.json"))
        .map(|(p, _, v)| {
            let id = page_of(p);
            (id.clone(), text(v, "/displayName").unwrap_or(id))
        })
        .collect();
    let title = |v: &Value| {
        // A title typed into the visual, when it is plain text.
        text(
            v,
            "/visual/visualContainerObjects/title/0/properties/text/expr/Literal/Value",
        )
        .or_else(|| {
            text(
                v,
                "/singleVisual/vcObjects/title/0/properties/text/expr/Literal/Value",
            )
        })
        .map(|t| t.trim_matches('\'').to_string())
        .filter(|t| !t.is_empty())
    };
    for (path, content, v) in &parsed {
        if path.ends_with("/visual.json") {
            let page = page_of(path);
            let page = pages.get(&page).cloned().unwrap_or(page);
            let kind = text(v, "/visual/visualType").unwrap_or_else(|| "visual".into());
            let id = text(v, "/name").unwrap_or_default();
            let name = title(v).unwrap_or_else(|| format!("{kind} {id}").trim().to_string());
            out.push(Visual {
                name: format!("{page} \u{203a} {name}"),
                path,
                line: 1,
                alone: Some(content),
                at: None,
                fields: fields_of(v),
            });
        } else if path.ends_with("/page.json") {
            let page = page_of(path);
            let page = pages.get(&page).cloned().unwrap_or(page);
            out.push(Visual {
                name: format!("{page} \u{203a} page filters"),
                path,
                line: 1,
                alone: Some(content),
                at: None,
                fields: fields_of(v),
            });
        } else if *path == "report.json" || path.ends_with("/report.json") {
            // Visuals are in the file in the order they are read here, so one
            // pass finds them all.
            let (mut from, mut at) = (0usize, 1u32);
            let spans = Spans::of(content);
            let place = |p: &str| spans.get(p).map(|r| At::Bytes(r.start, r.end));
            let line_at = |p: &str| {
                spans.get(p).map_or(1, |r| {
                    content.as_bytes()[..r.start as usize]
                        .iter()
                        .filter(|b| **b == b'\n')
                        .count() as u32
                        + 1
                })
            };
            for (si, s) in v
                .get("sections")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                let page = text(s, "/displayName")
                    .or_else(|| text(s, "/name"))
                    .unwrap_or_default();
                for (i, vc) in s
                    .get("visualContainers")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let config: Value = match vc.get("config") {
                        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
                        Some(v) => v.clone(),
                        None => Value::Null,
                    };
                    let kind = text(&config, "/singleVisual/visualType")
                        .unwrap_or_else(|| "visual".into());
                    let own = text(&config, "/name").filter(|id| !id.is_empty());
                    let found = own.as_deref().and_then(|id| content[from..].find(id));
                    if let Some(skip) = found {
                        at += content[from..from + skip].matches('\n').count() as u32;
                        from += skip;
                    }
                    let line = if found.is_some() { at } else { 1 };
                    let id = own.unwrap_or_else(|| (i + 1).to_string());
                    let name = title(&config).unwrap_or_else(|| format!("{kind} {id}"));
                    out.push(Visual {
                        name: format!("{page} \u{203a} {name}"),
                        path,
                        line,
                        alone: None,
                        at: place(&format!("/sections/{si}/visualContainers/{i}")),
                        fields: fields_of(vc),
                    });
                }
                for (k, f) in s.as_object().into_iter().flatten() {
                    if k != "visualContainers" {
                        let p = format!("/sections/{si}/{k}");
                        out.push(Visual {
                            name: format!("{page} \u{203a} page filters"),
                            path,
                            line: line_at(&p),
                            alone: None,
                            at: place(&p),
                            fields: fields_of(f),
                        });
                    }
                }
            }
            for (k, f) in v.as_object().into_iter().flatten() {
                if k != "sections" {
                    let p = format!("/{k}");
                    out.push(Visual {
                        name: "report filters".into(),
                        path,
                        line: line_at(&p),
                        alone: None,
                        at: place(&p),
                        fields: fields_of(f),
                    });
                }
            }
        } else if path.ends_with(".bookmark.json") {
            let name = text(v, "/displayName").unwrap_or_default();
            out.push(Visual {
                name: format!("bookmark {name}"),
                path,
                line: 1,
                alone: Some(content),
                at: None,
                fields: fields_of(v),
            });
        }
    }
    out.retain(|v| !v.fields.is_empty());
    out
}

/// Pointers of texts that should hold JSON and do not. Older reports keep
/// each visual that way.
fn broken(v: &Value, pointer: &str, out: &mut Vec<String>, depth: usize) {
    if depth > 64 {
        return;
    }
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                let at = format!("{pointer}/{k}");
                match v {
                    Value::String(s)
                        if matches!(
                            k.as_str(),
                            "config" | "filters" | "query" | "dataTransforms"
                        ) && s.starts_with(['{', '['])
                            && serde_json::from_str::<serde::de::IgnoredAny>(s).is_err() =>
                    {
                        out.push(at);
                    }
                    v => broken(v, &at, out, depth + 1),
                }
            }
        }
        Value::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                broken(v, &format!("{pointer}/{i}"), out, depth + 1);
            }
        }
        _ => {}
    }
}

pub fn read_report(b: &mut Builder, key: &ResourceKey, def: &DecodedDefinition) {
    for part in &def.parts {
        let Some(text) = part.text.as_deref() else {
            continue;
        };
        if !part.path.to_lowercase().ends_with(".json") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            unparsed(b, key, ProcessKind::Visual, &part.path, text);
            continue;
        };
        let mut bad = Vec::new();
        if part.path.ends_with("report.json") {
            broken(&v, "", &mut bad, 0);
        }
        if !bad.is_empty() {
            let spans = Spans::of(text);
            for pointer in bad {
                let p = process(b, key, ProcessKind::Visual, &part.path, &part.path, 1, None);
                let gap = Gap::new(UnknownReason::NotParsed, &pointer, 1);
                let extent = spans
                    .get(&pointer)
                    .and_then(|r| At::Bytes(r.start, r.end).extent(b, p));
                let words = v.pointer(&pointer).and_then(Value::as_str).unwrap_or("");
                b.within(extent, |b| b.gap(p, &gap, words));
            }
        }
    }
    let name = b
        .graph
        .item(key)
        .map(|i| i.name.clone())
        .unwrap_or_default();
    let model = match model_of(b, key, def) {
        Ok(k) => Place::Item(k),
        Err(subject) => {
            let p = process(
                b,
                key,
                ProcessKind::Visual,
                &name,
                "definition.pbir",
                1,
                None,
            );
            let words: Vec<String> = visuals(def)
                .into_iter()
                .flat_map(|v| v.fields)
                .flat_map(|f| match f {
                    Bound::Field(t, n) => vec![t, n],
                    Bound::Level(t, h, l) => vec![t, h, l],
                })
                .collect();
            let gap = Gap::new(UnknownReason::OutsideSource, subject, 1);
            if let Some(at) = b.gap(p, &gap, &quoted(&words)) {
                b.cover_item(key, at);
            }
            return;
        }
    };
    let report = b.dataset(Place::Item(key.clone()), "", &name, DatasetKind::Report);
    // Measures kept in the report itself.
    let mut own: HashMap<(String, String), NodeId> = HashMap::new();
    for part in def
        .parts
        .iter()
        .filter(|p| p.path.ends_with("reportExtensions.json"))
    {
        let Some(v) = part
            .text
            .as_deref()
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
        else {
            continue;
        };
        let spans = Spans::of(part.text.as_deref().unwrap_or(""));
        for (ei, e) in v
            .get("entities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let table = e.get("name").and_then(Value::as_str).unwrap_or("");
            for (mi, m) in e
                .get("measures")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                let (Some(n), Some(text)) = (
                    m.get("name").and_then(Value::as_str),
                    m.get("expression").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let p = process(
                    b,
                    key,
                    ProcessKind::Measure,
                    &format!("{table}[{n}]"),
                    &part.path,
                    1,
                    None,
                );
                let names = names_in(b, &model, key);
                b.extent = spans
                    .get(&format!("/entities/{ei}/measures/{mi}"))
                    .and_then(|r| At::Bytes(r.start, r.end).extent(b, p));
                let f = names.read(
                    b,
                    text,
                    &Home {
                        process: p,
                        line: 1,
                        table: None,
                    },
                );
                let to = b.node(report, NodeKind::Measure, n);
                write_node(b, to, &f, p, 1, Evidence::Parsed);
                b.extent = None;
                own.insert((table.to_lowercase(), n.to_lowercase()), to);
            }
        }
    }
    for v in visuals(def) {
        let p = process(b, key, ProcessKind::Visual, &v.name, v.path, v.line, None);
        let to = b.node(
            report,
            NodeKind::Visual,
            &format!("{} ({})", v.name, v.path),
        );
        b.extent = match (v.alone, v.at) {
            (Some(text), _) => b.piece(p, 1, text.lines().count() as u32 + 1),
            (None, Some(at)) => at.extent(b, p),
            _ => None,
        };
        let mut f = Field::default();
        for x in &v.fields {
            let (table, field) = match x {
                Bound::Field(t, n) => (t.clone(), n.clone()),
                Bound::Level(t, h, l) => (t.clone(), format!("{h} \u{203a} {l}")),
            };
            let line = v.line_of(match x {
                Bound::Field(_, n) | Bound::Level(_, _, n) => n,
            });
            if let Some(n) = own.get(&(table.to_lowercase(), field.to_lowercase())) {
                b.column_use(*n, p, line, false);
                b.saw(p, &field, line, Site::All);
                f.origins.insert(*n, Usage::Transformation);
                continue;
            }
            let hit = b.find_dataset(&model, "", &table).map(|ds| {
                (
                    b.graph.datasets[ds as usize].known.is_some(),
                    b.graph.find_column(ds, &field),
                )
            });
            match hit {
                Some((_, Some(n))) => {
                    b.column_use(n, p, line, false);
                    b.saw(p, &table, line, Site::All);
                    match x {
                        Bound::Field(..) => b.saw(p, &field, line, Site::All),
                        Bound::Level(_, h, l) => {
                            b.saw(p, h, line, Site::All);
                            b.saw(p, l, line, Site::All);
                        }
                    }
                    f.origins.insert(n, Usage::Transformation);
                }
                // The model was read and holds no such field.
                Some((true, None)) => {
                    f.gaps.insert(Gap::new(
                        UnknownReason::ColumnNotFound,
                        format!("{table}[{field}]"),
                        line,
                    ));
                }
                // The model was not read, which is said where items are
                // listed. The report still names the field.
                _ => {
                    b.saw(p, &table, line, Site::All);
                    b.saw(p, &field, line, Site::All);
                    let ds = b.dataset(model.clone(), "", &table, DatasetKind::ModelTable);
                    let n = b.column(ds, &field);
                    b.column_use(n, p, line, false);
                    f.origins.insert(n, Usage::Transformation);
                }
            }
        }
        write_node(b, to, &f, p, v.line, Evidence::Declared);
        b.extent = None;
    }
}

/// The names a finished model offers, for measures a report adds to it.
fn names_in(b: &Builder, model: &Place, report: &ResourceKey) -> Names {
    let mut names = Names {
        model: match model {
            Place::Item(k) => k.clone(),
            Place::External(_) => report.clone(),
        },
        tables: HashMap::new(),
        columns: HashMap::new(),
        measures: HashMap::new(),
    };
    for (i, d) in b.graph.datasets.iter().enumerate() {
        if d.place == *model && d.kind == DatasetKind::ModelTable {
            names.tables.insert(d.name.to_lowercase(), i as DatasetId);
        }
    }
    for (i, n) in b.graph.nodes.iter().enumerate() {
        let d = &b.graph.datasets[n.dataset as usize];
        if d.place != *model || d.kind != DatasetKind::ModelTable {
            continue;
        }
        let lower = n.name.to_lowercase();
        match n.kind {
            NodeKind::Column => {
                names
                    .columns
                    .insert((d.name.to_lowercase(), lower), i as NodeId);
            }
            NodeKind::Measure => names.measures.entry(lower).or_default().push(i as NodeId),
            _ => {}
        }
    }
    names
}
