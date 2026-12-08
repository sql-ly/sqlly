//! What Oracle's `GRAPH_TABLE` rejects that ISO SQL/PGQ (and the shared
//! parser) accepts, so the editor can flag it before the round trip
//! (features 1 and 4 on Oracle). Each issue carries the ORA- code the server
//! raises; every one was reproduced on Oracle AI Database 26ai Free
//! (23.26.4):
//!
//! | Pattern | Oracle error |
//! |---|---|
//! | `(a:Person)` colon label | ORA-00907 missing right parenthesis |
//! | `(a IS !Person)` negated label | ORA-40951 complex label expressions |
//! | `(a IS %)` wildcard label | ORA-00911 invalid character |
//! | `->*`, `->+` | ORA-40985 unsupported quantifier |
//! | `->{1,}` | ORA-40984 invalid bounded quantifier |
//! | `->?` | ORA-49003 question mark not supported |
//! | `~[e]~` undirected edge | ORA-00911 invalid character |
//! | `{name: 'x'}` property map | ORA-00907 missing right parenthesis |
//! | `ANY SHORTEST`, `ALL SHORTEST`, `ANY`, `SHORTEST k` | ORA-40987 path pattern is not specified |
//! | `TRAIL`, `ACYCLIC`, `SIMPLE`, `WALK` | ORA-00927 missing equal sign |
//! | `… \| …` path alternation | ORA-40997 invalid path pattern expression |
//! | `GRAPH_TABLE (g MATCH …)` with no `COLUMNS` | ORA-40997 |
//! | `COLUMNS (e.since)` where `e` is under a quantifier, outside an aggregate | ORA-40990 invalid reference of group variable |
//! | `->{1,10000}` | ORA-04036 PGA limit (warning from an upper bound above [`LARGE_UPPER_BOUND`]: Oracle unrolls bounded quantifiers, `{1,100}` over four rows already took minutes) |
//!
//! Supported and therefore not flagged: `IS A|B`, `IS A&B`, parenthesised
//! label expressions, `->`, `<-`, `-`, `<->`, abbreviated edges, bounded
//! quantifiers (`{n}`, `{n,m}`, `{,m}`, `{0,m}`), quantified groups with a
//! `WHERE`, path variables, element and graph-pattern `WHERE`,
//! comma-separated paths, `ONE ROW PER VERTEX|STEP`, `a.*`,
//! `IS SOURCE OF`, `MATCHNUM()`.

use serde::Serialize;
use sqlly_lang::graph::locate::find_graph_table_calls;
use sqlly_lang::graph::pattern::{
    EdgeDirection, GraphPattern, LabelExpr, LabelSyntax, PathElement, Quantifier, Span,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum OracleIssueKind {
    ColonLabel,
    NegatedLabel,
    WildcardLabel,
    UnboundedQuantifier,
    QuestionQuantifier,
    UndirectedEdge,
    PropertyMap,
    PathSearchPrefix,
    PathMode,
    PathAlternation,
    MissingColumns,
    GroupVariableInColumns,
    /// A warning, not an error: an upper bound above [`LARGE_UPPER_BOUND`].
    LargeUpperBound,
}

/// Upper bound above which a quantifier is flagged as expensive.
pub const LARGE_UPPER_BOUND: u32 = 20;

/// Aggregates that may take a group variable in `COLUMNS`.
const AGGREGATES: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "listagg",
    "json_arrayagg",
    "array_agg",
];

impl OracleIssueKind {
    /// Stable key (`graph.engines.oracle.<key>` for whoever translates it).
    pub fn key(self) -> &'static str {
        match self {
            OracleIssueKind::ColonLabel => "colon_label",
            OracleIssueKind::NegatedLabel => "negated_label",
            OracleIssueKind::WildcardLabel => "wildcard_label",
            OracleIssueKind::UnboundedQuantifier => "unbounded_quantifier",
            OracleIssueKind::QuestionQuantifier => "question_quantifier",
            OracleIssueKind::UndirectedEdge => "undirected_edge",
            OracleIssueKind::PropertyMap => "property_map",
            OracleIssueKind::PathSearchPrefix => "path_search_prefix",
            OracleIssueKind::PathMode => "path_mode",
            OracleIssueKind::PathAlternation => "path_alternation",
            OracleIssueKind::MissingColumns => "missing_columns",
            OracleIssueKind::GroupVariableInColumns => "group_variable_in_columns",
            OracleIssueKind::LargeUpperBound => "large_upper_bound",
        }
    }

    /// True for performance warnings Oracle may still run.
    pub fn is_warning(self) -> bool {
        self == OracleIssueKind::LargeUpperBound
    }

    /// The error Oracle raises for it.
    pub fn ora_code(self) -> &'static str {
        match self {
            OracleIssueKind::ColonLabel | OracleIssueKind::PropertyMap => "ORA-00907",
            OracleIssueKind::NegatedLabel => "ORA-40951",
            OracleIssueKind::WildcardLabel | OracleIssueKind::UndirectedEdge => "ORA-00911",
            OracleIssueKind::UnboundedQuantifier => "ORA-40985",
            OracleIssueKind::QuestionQuantifier => "ORA-49003",
            OracleIssueKind::PathSearchPrefix => "ORA-40987",
            OracleIssueKind::PathMode => "ORA-00927",
            OracleIssueKind::PathAlternation | OracleIssueKind::MissingColumns => "ORA-40997",
            OracleIssueKind::GroupVariableInColumns => "ORA-40990",
            OracleIssueKind::LargeUpperBound => "ORA-04036",
        }
    }

    /// English text (untranslated; product names and ORA codes only).
    pub fn message(self) -> &'static str {
        match self {
            OracleIssueKind::ColonLabel => "Oracle writes labels with IS, not a colon",
            OracleIssueKind::NegatedLabel => "Oracle does not support negated labels (!)",
            OracleIssueKind::WildcardLabel => "Oracle does not support the % label wildcard",
            OracleIssueKind::UnboundedQuantifier => {
                "Oracle needs an upper bound on path quantifiers, e.g. {1,5}"
            }
            OracleIssueKind::QuestionQuantifier => "Oracle does not support ?; write {0,1}",
            OracleIssueKind::UndirectedEdge => {
                "Oracle has no undirected edges (~); use - for either direction"
            }
            OracleIssueKind::PropertyMap => {
                "Oracle does not support property maps; use WHERE inside the element"
            }
            OracleIssueKind::PathSearchPrefix => {
                "Oracle does not support ANY/ALL/SHORTEST path search prefixes"
            }
            OracleIssueKind::PathMode => {
                "Oracle does not support WALK/TRAIL/ACYCLIC/SIMPLE path modes"
            }
            OracleIssueKind::PathAlternation => "Oracle does not support | between path patterns",
            OracleIssueKind::MissingColumns => "Oracle requires a COLUMNS clause in GRAPH_TABLE",
            OracleIssueKind::GroupVariableInColumns => {
                "A variable under a quantifier can only be used in COLUMNS inside an aggregate"
            }
            OracleIssueKind::LargeUpperBound => {
                "Oracle expands bounded quantifiers; a large upper bound is slow and memory hungry"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OracleIssue {
    pub kind: OracleIssueKind,
    /// Byte span in the text the caller passed.
    pub span: Span,
}

/// Oracle issues in a parsed pattern. `text` is the pattern text the spans
/// point into (used to tell `?` from `{0,1}`).
pub fn pattern_issues(pattern: &GraphPattern, text: &str) -> Vec<OracleIssue> {
    let mut out = Vec::new();
    for p in &pattern.paths {
        if p.search.is_some() {
            out.push(issue(OracleIssueKind::PathSearchPrefix, p.span));
        }
        if p.mode.is_some() {
            out.push(issue(OracleIssueKind::PathMode, p.span));
        }
        elements(&p.elements, text, &mut out);
    }
    out.sort_by_key(|i| (i.span.start, i.span.end));
    out.dedup();
    out
}

fn issue(kind: OracleIssueKind, span: Span) -> OracleIssue {
    OracleIssue { kind, span }
}

fn quantifier(q: &Quantifier, text: &str, out: &mut Vec<OracleIssue>) {
    if q.is_unbounded() {
        out.push(issue(OracleIssueKind::UnboundedQuantifier, q.span));
    } else if q.span.slice(text).trim() == "?" {
        out.push(issue(OracleIssueKind::QuestionQuantifier, q.span));
    } else if q.max.is_some_and(|m| m > LARGE_UPPER_BOUND) {
        out.push(issue(OracleIssueKind::LargeUpperBound, q.span));
    }
}

fn label(expr: &LabelExpr, out: &mut Vec<OracleIssue>, fallback: Span) {
    match expr {
        LabelExpr::Label(_) => {}
        LabelExpr::Wildcard(span) => out.push(issue(OracleIssueKind::WildcardLabel, *span)),
        LabelExpr::Not(inner) => {
            let span = inner
                .names()
                .first()
                .map(|i| i.span)
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback);
            out.push(issue(OracleIssueKind::NegatedLabel, span));
            label(inner, out, fallback);
        }
        LabelExpr::And(v) | LabelExpr::Or(v) => v.iter().for_each(|e| label(e, out, fallback)),
    }
}

fn filler(f: &sqlly_lang::graph::pattern::ElementFiller, out: &mut Vec<OracleIssue>) {
    if let Some(slot) = &f.label {
        if slot.syntax == LabelSyntax::Colon {
            out.push(issue(OracleIssueKind::ColonLabel, slot.span));
        }
        if let Some(expr) = &slot.expr {
            label(expr, out, slot.span);
        }
    }
    if let (Some(first), Some(last)) = (f.properties.first(), f.properties.last()) {
        out.push(issue(
            OracleIssueKind::PropertyMap,
            first.key.span.cover(last.value.span),
        ));
    }
}

fn elements(list: &[PathElement], text: &str, out: &mut Vec<OracleIssue>) {
    for e in list {
        match e {
            PathElement::Vertex(v) => filler(&v.filler, out),
            PathElement::Edge(ed) => {
                filler(&ed.filler, out);
                if ed.direction == EdgeDirection::Undirected {
                    out.push(issue(OracleIssueKind::UndirectedEdge, ed.span));
                }
                if let Some(q) = &ed.quantifier {
                    quantifier(q, text, out);
                }
            }
            PathElement::Group(g) => {
                if g.alternatives.len() > 1 {
                    out.push(issue(OracleIssueKind::PathAlternation, g.span));
                }
                if let Some(q) = &g.quantifier {
                    quantifier(q, text, out);
                }
                for alt in &g.alternatives {
                    elements(alt, text, out);
                }
            }
        }
    }
}

/// Oracle issues in every `GRAPH_TABLE(…)` of `sql`, with spans into `sql`.
/// Parse errors are not repeated here (the grammar slice reports them).
pub fn graph_table_issues(sql: &str) -> Vec<OracleIssue> {
    let mut out = Vec::new();
    for call in find_graph_table_calls(sql) {
        let base = call.pattern_span.start;
        let text = call.pattern_span.slice(sql);
        for i in pattern_issues(&call.pattern.pattern, text) {
            out.push(OracleIssue {
                kind: i.kind,
                span: i.span.shifted(base),
            });
        }
        if call.closed && call.match_span.is_some() && call.columns_span.is_none() {
            out.push(issue(OracleIssueKind::MissingColumns, call.span));
        }
        if let Some(cols) = call.columns_span {
            let groups = group_variables(&call.pattern.pattern);
            out.extend(group_variable_refs(sql, cols, &groups));
        }
    }
    out
}

/// Variables declared under a quantifier (Oracle "group variables").
pub fn group_variables(pattern: &GraphPattern) -> Vec<String> {
    fn walk(list: &[PathElement], quantified: bool, out: &mut Vec<String>) {
        for e in list {
            let (var, q) = match e {
                PathElement::Vertex(v) => (v.filler.variable.as_ref(), quantified),
                PathElement::Edge(ed) => (
                    ed.filler.variable.as_ref(),
                    quantified || ed.quantifier.is_some(),
                ),
                PathElement::Group(g) => {
                    let q = quantified || g.quantifier.is_some();
                    for alt in &g.alternatives {
                        walk(alt, q, out);
                    }
                    continue;
                }
            };
            if let Some(v) = var
                && q
                && !out.iter().any(|x| x.eq_ignore_ascii_case(&v.name))
            {
                out.push(v.name.clone());
            }
        }
    }
    let mut out = Vec::new();
    for p in &pattern.paths {
        walk(&p.elements, false, &mut out);
    }
    out
}

/// `COLUMNS` items that reference a group variable (`e.x`, `VERTEX_ID(e)`) outside an
/// aggregate call. Items are split on top-level commas; quotes and nested
/// parentheses are respected.
fn group_variable_refs(sql: &str, cols: Span, groups: &[String]) -> Vec<OracleIssue> {
    if groups.is_empty() {
        return Vec::new();
    }
    let body = cols.slice(sql);
    let bytes = body.as_bytes();
    let mut items: Vec<(usize, usize)> = Vec::new();
    let (mut depth, mut start, mut quote) = (0i32, 0usize, None::<u8>);
    for (i, &b) in bytes.iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None => match b {
                b'\'' | b'"' => quote = Some(b),
                b'(' => depth += 1,
                b')' => depth -= 1,
                b',' if depth == 0 => {
                    items.push((start, i));
                    start = i + 1;
                }
                _ => {}
            },
        }
    }
    items.push((start, bytes.len()));
    let mut out = Vec::new();
    for (s, e) in items {
        let item = &body[s..e];
        let lead = item.trim_start();
        let lead_word: String = lead
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect::<String>()
            .to_ascii_lowercase();
        if AGGREGATES.contains(&lead_word.as_str())
            && lead[lead_word.len()..].trim_start().starts_with('(')
        {
            continue;
        }
        if let Some((at, len)) = first_group_reference(item, groups) {
            let abs = cols.start + s + at;
            out.push(issue(
                OracleIssueKind::GroupVariableInColumns,
                Span::new(abs, abs + len),
            ));
        }
    }
    out
}

/// Offset and length of the first identifier in `item` naming a group
/// variable, outside string literals and not after a `.` (a property name).
fn first_group_reference(item: &str, groups: &[String]) -> Option<(usize, usize)> {
    let b = item.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'\'' {
            i += 1;
            while i < b.len() && b[i] != b'\'' {
                i += 1;
            }
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' || c == b'"' {
            let start = i;
            let (name, end) = if c == b'"' {
                let close = item[i + 1..].find('"').map_or(b.len(), |p| i + 1 + p);
                (&item[i + 1..close], (close + 1).min(b.len()))
            } else {
                let mut j = i;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'$')
                {
                    j += 1;
                }
                (&item[i..j], j)
            };
            let after_dot = start > 0 && b[start - 1] == b'.';
            if !after_dot && groups.iter().any(|g| g.eq_ignore_ascii_case(name)) {
                return Some((start, end - start));
            }
            i = end;
            continue;
        }
        i += 1;
    }
    None
}
