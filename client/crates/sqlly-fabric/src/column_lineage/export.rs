//! The graph and its answers as JSON, CSV, Markdown, Mermaid and
//! OpenLineage.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde_json::{Value, json};

use super::graph::{
    ColumnGraph, DatasetId, Edge, Evidence, NodeKind, Place, ProcessId, ProcessKind, StarPass,
    UnknownReason, Usage,
};
use super::impact::{Effect, Hit, Impact, Open, Reached, Sources, coverage};
use crate::export::{csv_field, md_cell};
use crate::model::ItemType;

/// Rows of any one Markdown table; the rest are counted.
const MD_ROWS: usize = 200;
/// Tables in one Mermaid diagram.
const MERMAID_EDGES: usize = 200;

/// A plain word for what kind of thing a process is.
pub fn kind_word(k: ProcessKind) -> &'static str {
    match k {
        ProcessKind::View => "view",
        ProcessKind::Procedure => "procedure",
        ProcessKind::Function => "function",
        ProcessKind::Notebook => "notebook",
        ProcessKind::Copy => "copy",
        ProcessKind::Script => "script",
        ProcessKind::Pipeline => "pipeline activity",
        ProcessKind::Dataflow => "dataflow query",
        ProcessKind::Shortcut => "shortcut",
        ProcessKind::ModelTable => "model table",
        ProcessKind::Measure => "measure",
        ProcessKind::CalculatedColumn => "calculated column",
        ProcessKind::SecurityRule => "security rule",
        ProcessKind::Relationship => "relationship",
        ProcessKind::Visual => "visual",
        ProcessKind::Run => "OpenLineage job",
    }
}

fn at(path: &str, line: u32) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!("{path}:{line}")
    }
}

// ---- answers -------------------------------------------------------------

/// Unfollowed code that may involve the column, then all the rest.
fn unfollowed<'o>(
    open: &'o [Open],
    elsewhere: &'o [Open],
) -> impl Iterator<Item = (&'static str, &'o Open)> {
    let mark = |status: &'static str| move |o: &'o Open| (status, o);
    open.iter()
        .map(mark("not_followed"))
        .chain(elsewhere.iter().map(mark("not_followed_elsewhere")))
}

/// The code of a row, and every place when it stands for several.
fn open_code(o: &Open) -> String {
    if o.count < 2 {
        return o.subject.clone();
    }
    let more = if o.places.len() < o.count {
        ", \u{2026}"
    } else {
        ""
    };
    format!(
        "{} ({} places: {}{more})",
        o.subject,
        o.count,
        o.places.join(", ")
    )
}

const NOT_NAMED: &str =
    "Nothing that was read names this column. Check the spelling before relying on this answer.";

pub fn impact_json(i: &Impact) -> Value {
    json!({
        "table": i.table,
        "column": i.column,
        "column_listed": i.listed,
        "column_named": i.named,
        "summary": {
            "breaks": i.count(Effect::Breaks),
            "changes": i.count(Effect::Changes),
            "stale": i.count(Effect::Stale),
            "possible": i.possible.len(),
            "not_followed": i.open.len(),
            "not_followed_elsewhere": i.elsewhere.len(),
        },
        "affected": i.hits,
        "columns": i.columns,
        "possible": i.possible,
        "not_followed": i.open,
        "not_followed_elsewhere": i.elsewhere,
        "coverage": i.coverage,
        "masking_note": i.masking_note,
    })
}

pub fn sources_json(s: &Sources) -> Value {
    json!({
        "table": s.table,
        "column": s.column,
        "column_named": s.named,
        "sources": s.columns,
        "possible": s.possible,
        "not_followed": s.open,
        "not_followed_elsewhere": s.elsewhere,
        "coverage": s.coverage,
        "masking_note": s.masking_note,
    })
}

fn csv_row(out: &mut String, cells: &[&str]) {
    for (i, c) in cells.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&csv_field(c));
    }
    out.push_str("\r\n");
}

/// What a table of rows would otherwise not say: that a limit was reached.
const CUT_SHORT: &str = "A size limit was reached, so this is incomplete.";

pub fn impact_csv(i: &Impact) -> String {
    let mut out = String::new();
    csv_row(
        &mut out,
        &[
            "table",
            "column",
            "status",
            "effect",
            "kind",
            "name",
            "reads",
            "direct",
            "evidence",
            "usage",
            "path",
            "line",
            "stops_refreshing",
            "detail",
        ],
    );
    let mut row = |status: &str, h: &Hit| {
        csv_row(
            &mut out,
            &[
                &i.table,
                &i.column,
                status,
                h.effect.id(),
                kind_word(h.kind),
                &h.label,
                &h.reads,
                if h.direct { "yes" } else { "no" },
                h.evidence.id(),
                h.usage.map_or("", Usage::id),
                &h.path,
                &h.line.to_string(),
                &h.stops_refreshing.join("; "),
                "",
            ],
        );
    };
    i.hits.iter().for_each(|h| row("found", h));
    i.possible.iter().for_each(|h| row("possible", h));
    for (status, o) in unfollowed(&i.open, &i.elsewhere) {
        csv_row(
            &mut out,
            &[
                &i.table,
                &i.column,
                status,
                "",
                o.reason.id(),
                &o.label,
                "",
                "",
                "",
                "",
                &o.path,
                &o.line.to_string(),
                "",
                &open_code(o),
            ],
        );
    }
    if !i.named {
        csv_row(
            &mut out,
            &[
                &i.table,
                &i.column,
                "not_named",
                "",
                "",
                "",
                "",
                "",
                "",
                "",
                "",
                "",
                "",
                NOT_NAMED,
            ],
        );
    }
    for (item, reason) in &i.coverage.not_read {
        csv_row(
            &mut out,
            &[
                &i.table, &i.column, "not_read", "", "", item, "", "", "", "", "", "", "", reason,
            ],
        );
    }
    if i.coverage.truncated {
        csv_row(
            &mut out,
            &[
                &i.table, &i.column, "limit", "", "", "", "", "", "", "", "", "", "", CUT_SHORT,
            ],
        );
    }
    out
}

pub fn sources_csv(s: &Sources) -> String {
    let mut out = String::new();
    csv_row(
        &mut out,
        &[
            "table", "column", "status", "source", "evidence", "usage", "hops", "path", "line",
            "detail",
        ],
    );
    for (status, list) in [("found", &s.columns), ("possible", &s.possible)] {
        for r in list {
            let first = r.steps.last();
            csv_row(
                &mut out,
                &[
                    &s.table,
                    &s.column,
                    status,
                    &r.label,
                    r.evidence.id(),
                    r.usage.id(),
                    &r.hops.to_string(),
                    first.map_or("", |s| &s.path),
                    &first.map_or(String::new(), |s| s.line.to_string()),
                    first.map_or("", |s| &s.expression),
                ],
            );
        }
    }
    for (status, o) in unfollowed(&s.open, &s.elsewhere) {
        csv_row(
            &mut out,
            &[
                &s.table,
                &s.column,
                status,
                &o.label,
                "",
                o.reason.id(),
                "",
                &o.path,
                &o.line.to_string(),
                &open_code(o),
            ],
        );
    }
    if !s.named {
        csv_row(
            &mut out,
            &[
                &s.table,
                &s.column,
                "not_named",
                "",
                "",
                "",
                "",
                "",
                "",
                NOT_NAMED,
            ],
        );
    }
    for (item, reason) in &s.coverage.not_read {
        csv_row(
            &mut out,
            &[
                &s.table, &s.column, "not_read", item, "", "", "", "", "", reason,
            ],
        );
    }
    if s.coverage.truncated {
        csv_row(
            &mut out,
            &[
                &s.table, &s.column, "limit", "", "", "", "", "", "", CUT_SHORT,
            ],
        );
    }
    out
}

fn md_more(out: &mut String, total: usize) {
    if total > MD_ROWS {
        let _ = writeln!(out, "\n{} more not shown.", total - MD_ROWS);
    }
}

fn md_hits(out: &mut String, hits: &[&Hit]) {
    out.push_str("| What | Kind | Reads | Evidence | Where |\n|---|---|---|---|---|\n");
    for h in hits.iter().take(MD_ROWS) {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            md_cell(&h.label),
            kind_word(h.kind),
            md_cell(&h.reads),
            evidence_word(h.evidence),
            md_cell(&at(&h.path, h.line)),
        );
    }
    md_more(out, hits.len());
    out.push('\n');
}

fn evidence_word(e: Evidence) -> &'static str {
    match e {
        Evidence::Observed => "observed in a run",
        Evidence::Declared => "declared",
        Evidence::Parsed => "read from code",
        Evidence::NameMatch => "name match only",
    }
}

fn md_open(out: &mut String, open: &[Open], title: &str, note: &str) {
    if open.is_empty() {
        return;
    }
    let _ = writeln!(out, "### {title} ({})\n\n{note}\n", open.len());
    out.push_str("| Where | Reason | Code |\n|---|---|---|\n");
    for o in open.iter().take(MD_ROWS) {
        let place = match at(&o.path, o.line) {
            p if p.is_empty() => o.label.clone(),
            p => format!("{} ({p})", o.label),
        };
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            md_cell(&place),
            o.reason.id().replace('_', " "),
            md_cell(&open_code(o))
        );
    }
    md_more(out, open.len());
    out.push('\n');
}

fn md_unfollowed(out: &mut String, open: &[Open], elsewhere: &[Open]) {
    let code = open.partition_point(|o| o.reason != UnknownReason::OnlyInComments);
    md_open(
        out,
        &open[..code],
        "Could not be followed",
        "These may involve the column. Check them by hand.",
    );
    md_open(
        out,
        elsewhere,
        "Not followed elsewhere",
        "None of these is known to involve the column, and none was followed. A row that says unread table reads a column of this name from a table whose definition was not read: it may be this table under another name.",
    );
    md_open(
        out,
        &open[code..],
        "Only in comments",
        "Comments here name the column or its table, and nothing else does.",
    );
}

fn md_coverage(out: &mut String, c: &super::impact::Coverage) {
    let _ = writeln!(
        out,
        "Read {} of {} items that can hold column lineage; {} places in them could not be followed.",
        c.inspected, c.total, c.unknowns
    );
    if c.truncated {
        out.push_str("A size limit was reached, so this is incomplete.\n");
    }
    if !c.not_read.is_empty() {
        out.push_str("\nNot read:\n\n");
        for (item, reason) in c.not_read.iter().take(MD_ROWS) {
            if reason.is_empty() {
                let _ = writeln!(out, "- {}", md_cell(item));
            } else {
                let _ = writeln!(out, "- {}: {}", md_cell(item), md_cell(reason));
            }
        }
        md_more(out, c.not_read.len());
    }
}

fn md_note(out: &mut String, note: Option<&str>) {
    if let Some(note) = note {
        let _ = writeln!(out, "**{}**\n", md_cell(note));
    }
}

/// The impact as a pull request comment.
pub fn impact_markdown(i: &Impact) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## Dropping or renaming {} in {}\n",
        md_cell(&i.column),
        md_cell(&i.table)
    );
    md_note(&mut out, i.masking_note.as_deref());
    let _ = writeln!(
        out,
        "Breaks: {}. May change: {}. Stops being refreshed: {}. Linked by name only: {}. Could not be followed: {}.\n",
        i.count(Effect::Breaks),
        i.count(Effect::Changes),
        i.count(Effect::Stale),
        i.possible.len(),
        i.open.len()
    );
    if !i.named {
        let _ = writeln!(out, "**{NOT_NAMED}**\n");
    } else if !i.listed {
        out.push_str("No catalog or definition lists this column; it is known only from code that names it.\n\n");
    }
    for (effect, title) in [
        (Effect::Breaks, "Breaks"),
        (Effect::Changes, "May change (reads every column)"),
        (Effect::Stale, "Stops being refreshed"),
    ] {
        let hits: Vec<&Hit> = i.hits.iter().filter(|h| h.effect == effect).collect();
        if hits.is_empty() {
            continue;
        }
        let _ = writeln!(out, "### {title} ({})\n", hits.len());
        md_hits(&mut out, &hits);
        let tables: BTreeSet<&String> = hits.iter().flat_map(|h| &h.stops_refreshing).collect();
        if !tables.is_empty() {
            let names: Vec<String> = tables.iter().take(MD_ROWS).map(|t| md_cell(t)).collect();
            let _ = writeln!(
                out,
                "Tables that stop being refreshed: {}\n",
                names.join(", ")
            );
        }
    }
    if !i.possible.is_empty() {
        let _ = writeln!(out, "### Possible, by name only ({})\n", i.possible.len());
        md_hits(&mut out, &i.possible.iter().collect::<Vec<_>>());
    }
    md_unfollowed(&mut out, &i.open, &i.elsewhere);
    md_coverage(&mut out, &i.coverage);
    out
}

fn md_reached(out: &mut String, list: &[Reached]) {
    out.push_str("| Column | Used as | Evidence | Through |\n|---|---|---|---|\n");
    for r in list.iter().take(MD_ROWS) {
        let through = r.steps.last().map_or(String::new(), |s| {
            let place = at(&s.path, s.line);
            if place.is_empty() {
                s.process.clone()
            } else {
                format!("{} ({place})", s.process)
            }
        });
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            md_cell(&r.label),
            r.usage.id().replace('_', " "),
            evidence_word(r.evidence),
            md_cell(&through)
        );
    }
    md_more(out, list.len());
    out.push('\n');
}

pub fn sources_markdown(s: &Sources) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## Where {} in {} comes from\n",
        md_cell(&s.column),
        md_cell(&s.table)
    );
    md_note(&mut out, s.masking_note.as_deref());
    if !s.named {
        let _ = writeln!(out, "**{NOT_NAMED}**\n");
    }
    if s.columns.is_empty() {
        out.push_str("No source was found.\n\n");
    } else {
        md_reached(&mut out, &s.columns);
    }
    if !s.possible.is_empty() {
        let _ = writeln!(out, "### Possible, by name only ({})\n", s.possible.len());
        md_reached(&mut out, &s.possible);
    }
    md_unfollowed(&mut out, &s.open, &s.elsewhere);
    md_coverage(&mut out, &s.coverage);
    out
}

// ---- the whole graph -----------------------------------------------------

struct Ends {
    item: String,
    table: String,
    column: String,
}

fn ends(g: &ColumnGraph, node: u32) -> Ends {
    let n = &g.nodes[node as usize];
    Ends {
        item: g.place_label(&g.datasets[n.dataset as usize].place),
        table: g.table_name(n.dataset),
        column: match n.kind {
            NodeKind::Rows => "(rows)".into(),
            _ => g.shown(&n.name).into_owned(),
        },
    }
}

/// The columns a star does not pass, as they may be shown.
fn left_out<'g>(g: &'g ColumnGraph, s: &'g StarPass) -> Vec<Cow<'g, str>> {
    s.except.iter().map(|name| g.shown(name)).collect()
}

fn link_json(g: &ColumnGraph, e: &Edge) -> Value {
    let (a, b) = (ends(g, e.from), ends(g, e.to));
    let p = &g.processes[e.process as usize];
    json!({
        "from": { "item": a.item, "table": a.table, "column": a.column },
        "to": { "item": b.item, "table": b.table, "column": b.column },
        "usage": e.usage,
        "evidence": e.evidence,
        "process": g.process_label(e.process),
        "process_kind": p.kind,
        "path": p.path,
        "line": e.line,
        "expression": e.expression,
    })
}

pub fn graph_json(g: &ColumnGraph) -> Value {
    json!({
        "links": g.edges.iter().map(|e| link_json(g, e)).collect::<Vec<_>>(),
        "all_columns": g.star_passes.iter().map(|s| json!({
            "from": g.dataset_label(s.from),
            "to": g.dataset_label(s.to),
            "except": left_out(g, s),
            "evidence": s.evidence,
            "process": g.process_label(s.process),
            "path": g.processes[s.process as usize].path,
            "line": s.line,
        })).collect::<Vec<_>>(),
        "unknown": g.unknowns.iter().map(|u| json!({
            "reason": u.reason,
            "process": g.process_label(u.process),
            "path": g.processes[u.process as usize].path,
            "line": u.line,
            "code": u.subject,
            "candidates": u.candidates.iter().map(|n| g.node_label(*n)).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "coverage": coverage(g),
        "masking_note": g.masking_note(),
    })
}

pub fn graph_csv(g: &ColumnGraph) -> String {
    let mut out = String::new();
    csv_row(
        &mut out,
        &[
            "record",
            "from_item",
            "from_table",
            "from_column",
            "to_item",
            "to_table",
            "to_column",
            "usage",
            "evidence",
            "process_kind",
            "process",
            "path",
            "line",
            "detail",
        ],
    );
    for e in &g.edges {
        let (a, b) = (ends(g, e.from), ends(g, e.to));
        let p = &g.processes[e.process as usize];
        csv_row(
            &mut out,
            &[
                "link",
                &a.item,
                &a.table,
                &a.column,
                &b.item,
                &b.table,
                &b.column,
                e.usage.id(),
                e.evidence.id(),
                kind_word(p.kind),
                &g.process_label(e.process),
                &p.path,
                &e.line.to_string(),
                &e.expression,
            ],
        );
    }
    for s in &g.star_passes {
        let p = &g.processes[s.process as usize];
        let place = |d: DatasetId| g.place_label(&g.datasets[d as usize].place);
        let except = left_out(g, s);
        let detail = if except.is_empty() {
            String::new()
        } else {
            format!("except {}", except.join(", "))
        };
        csv_row(
            &mut out,
            &[
                "all_columns",
                &place(s.from),
                &g.table_name(s.from),
                "*",
                &place(s.to),
                &g.table_name(s.to),
                "*",
                "identity",
                s.evidence.id(),
                kind_word(p.kind),
                &g.process_label(s.process),
                &p.path,
                &s.line.to_string(),
                &detail,
            ],
        );
    }
    for u in &g.unknowns {
        let p = &g.processes[u.process as usize];
        csv_row(
            &mut out,
            &[
                "unknown",
                "",
                "",
                "",
                "",
                "",
                "",
                u.reason.id(),
                "",
                kind_word(p.kind),
                &g.process_label(u.process),
                &p.path,
                &u.line.to_string(),
                &u.subject,
            ],
        );
    }
    out
}

/// `(from table, to table)` with how many column links and the weakest
/// evidence among them.
fn table_links(g: &ColumnGraph) -> BTreeMap<(DatasetId, DatasetId), (usize, Evidence)> {
    let mut out: BTreeMap<(DatasetId, DatasetId), (usize, Evidence)> = BTreeMap::new();
    let mut add = |a, b, e: Evidence| {
        if a != b {
            let v = out.entry((a, b)).or_insert((0, e));
            v.0 += 1;
            v.1 = v.1.min(e);
        }
    };
    for e in &g.edges {
        add(
            g.nodes[e.from as usize].dataset,
            g.nodes[e.to as usize].dataset,
            e.evidence,
        );
    }
    for s in &g.star_passes {
        add(s.from, s.to, s.evidence);
    }
    out
}

pub fn graph_markdown(g: &ColumnGraph) -> String {
    let mut out = String::from("# Column lineage\n\n");
    md_note(&mut out, g.masking_note().as_deref());
    md_coverage(&mut out, &coverage(g));
    let _ = writeln!(
        out,
        "\n## Links ({})\n",
        g.edges.len() + g.star_passes.len()
    );
    out.push_str("| From | To | Used as | Evidence | Through |\n|---|---|---|---|---|\n");
    let mut n = 0;
    for e in g.edges.iter().take(MD_ROWS) {
        n += 1;
        let p = &g.processes[e.process as usize];
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            md_cell(&g.node_label(e.from)),
            md_cell(&g.node_label(e.to)),
            e.usage.id().replace('_', " "),
            evidence_word(e.evidence),
            md_cell(&format!(
                "{} {}",
                g.process_label(e.process),
                at(&p.path, e.line)
            ))
        );
    }
    for s in g.star_passes.iter().take(MD_ROWS - n) {
        let _ = writeln!(
            out,
            "| {}, every column | {} | identity | {} | {} |",
            md_cell(&g.dataset_label(s.from)),
            md_cell(&g.dataset_label(s.to)),
            evidence_word(s.evidence),
            md_cell(&g.process_label(s.process))
        );
    }
    md_more(&mut out, g.edges.len() + g.star_passes.len());
    if !g.unknowns.is_empty() {
        let _ = writeln!(out, "\n## Could not be followed ({})\n", g.unknowns.len());
        out.push_str("| Where | Reason | Code |\n|---|---|---|\n");
        for u in g.unknowns.iter().take(MD_ROWS) {
            let p = &g.processes[u.process as usize];
            let _ = writeln!(
                out,
                "| {} | {} | {} |",
                md_cell(&format!(
                    "{} {}",
                    g.process_label(u.process),
                    at(&p.path, u.line)
                )),
                u.reason.id().replace('_', " "),
                md_cell(&u.subject)
            );
        }
        md_more(&mut out, g.unknowns.len());
    }
    out
}

fn mermaid_text(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '"' => "#quot;".to_string(),
            '#' => "#35;".to_string(),
            '<' => "#lt;".to_string(),
            '>' => "#gt;".to_string(),
            c if c.is_control() => " ".to_string(),
            c => c.to_string(),
        })
        .collect()
}

/// Tables as boxes; a dashed arrow is a name match.
pub fn graph_mermaid(g: &ColumnGraph) -> String {
    let mut out = String::from("flowchart LR\n");
    let links = table_links(g);
    let shown: Vec<_> = links.iter().take(MERMAID_EDGES).collect();
    let nodes: BTreeSet<DatasetId> = shown.iter().flat_map(|((a, b), _)| [*a, *b]).collect();
    for n in nodes {
        let _ = writeln!(out, "  t{n}[\"{}\"]", mermaid_text(&g.dataset_label(n)));
    }
    for ((a, b), (count, weakest)) in shown {
        let arrow = if *weakest == Evidence::NameMatch {
            "-.->"
        } else {
            "-->"
        };
        let _ = writeln!(out, "  t{a} {arrow}|{count}| t{b}");
    }
    if links.len() > MERMAID_EDGES {
        let _ = writeln!(
            out,
            "  %% {} more links not drawn",
            links.len() - MERMAID_EDGES
        );
    }
    out
}

// ---- OpenLineage ---------------------------------------------------------

const PRODUCER: &str = "https://sqlly.app";
const EVENT_SCHEMA: &str = "https://openlineage.io/spec/2-0-2/OpenLineage.json#/$defs/JobEvent";
const FACET_SCHEMA: &str = "https://openlineage.io/spec/facets/1-2-0/ColumnLineageDatasetFacet.json#/$defs/ColumnLineageDatasetFacet";
const SYMLINK_SCHEMA: &str = "https://openlineage.io/spec/facets/1-0-1/SymlinksDatasetFacet.json#/$defs/SymlinksDatasetFacet";
const OWN_SCHEMA: &str = "https://openlineage.io/spec/2-0-2/OpenLineage.json#/$defs/DatasetFacet";

/// Namespace, name and the OneLake location of a dataset, by the
/// OpenLineage naming rules for Fabric.
fn address(g: &ColumnGraph, id: DatasetId) -> (String, String, Option<(String, String)>) {
    let d = &g.datasets[id as usize];
    match &d.place {
        Place::External(ns) => {
            let ns = if ns.is_empty() { "unknown" } else { ns };
            (ns.to_string(), g.table_name(id), None)
        }
        Place::Item(k) => {
            let ws = k.workspace_id.to_lowercase();
            let item = g.item(k);
            let onelake = (
                format!("abfss://{ws}@onelake.dfs.fabric.microsoft.com"),
                if d.schema.is_empty() {
                    format!("{}/{}", k.item_id, d.name)
                } else {
                    format!("{}/Tables/{}/{}", k.item_id, d.schema, d.name)
                },
            );
            match item.map(|i| &i.item_type) {
                Some(ItemType::Lakehouse) if !d.schema.is_empty() => (
                    format!("fabric-lakehouse://{ws}"),
                    format!("{}.{}.{}", g.place_name(&d.place), d.schema, d.name),
                    Some(onelake),
                ),
                // A warehouse is named after its SQL endpoint, which the
                // definitions do not give; its OneLake path is exact.
                _ => (onelake.0, onelake.1, None),
            }
        }
    }
}

fn transformation(e: &Edge) -> Value {
    let subtype = match e.usage {
        Usage::Identity => "IDENTITY",
        Usage::Transformation => "TRANSFORMATION",
        Usage::Aggregation => "AGGREGATION",
        Usage::Join => "JOIN",
        Usage::GroupBy => "GROUP_BY",
        Usage::Filter => "FILTER",
        Usage::Sort => "SORT",
        Usage::Window => "WINDOW",
        Usage::Conditional => "CONDITIONAL",
    };
    json!({
        "type": if e.usage.is_direct() { "DIRECT" } else { "INDIRECT" },
        "subtype": subtype,
        "description": e.expression,
        "masking": false,
    })
}

/// One `JobEvent` per piece of code and output table: design-time metadata,
/// not a run. Name matches are kept out of the standard facet, where a
/// reader would take them for lineage, and listed in SQLly's own facet.
/// Links a run reported are left out: their own events say it better.
pub fn openlineage(g: &ColumnGraph, event_time: &str) -> Vec<Value> {
    type Group<'e> = (Vec<&'e Edge>, Vec<usize>);
    let mut groups: BTreeMap<(ProcessId, DatasetId), Group<'_>> = BTreeMap::new();
    for e in &g.edges {
        if e.evidence != Evidence::Observed {
            groups
                .entry((e.process, g.nodes[e.to as usize].dataset))
                .or_default()
                .0
                .push(e);
        }
    }
    for (i, s) in g.star_passes.iter().enumerate() {
        groups.entry((s.process, s.to)).or_default().1.push(i);
    }
    let input = |e: &Edge| {
        let n = &g.nodes[e.from as usize];
        let (ns, name, _) = address(g, n.dataset);
        json!({
            "namespace": ns,
            "name": name,
            "field": g.shown(&n.name),
            "transformations": [transformation(e)],
        })
    };
    groups
        .into_iter()
        .map(|((process, target), (edges, passes))| {
            let p = &g.processes[process as usize];
            let mut fields: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            let mut whole = Vec::new();
            let mut guesses = Vec::new();
            let mut evidence: BTreeMap<String, Evidence> = BTreeMap::new();
            let mut inputs: BTreeSet<DatasetId> = BTreeSet::new();
            for e in edges {
                let from = &g.nodes[e.from as usize];
                let to = &g.nodes[e.to as usize];
                // Row counts have no field to name.
                if from.kind == NodeKind::Rows {
                    continue;
                }
                if e.evidence == Evidence::NameMatch {
                    let (ns, name, _) = address(g, from.dataset);
                    guesses.push(json!({
                        "namespace": ns, "name": name, "column": g.shown(&from.name),
                        "field": g.shown(&to.name),
                    }));
                    continue;
                }
                inputs.insert(from.dataset);
                if to.kind == NodeKind::Rows {
                    whole.push(input(e));
                } else {
                    fields.entry(g.shown(&to.name).into_owned()).or_default().push(input(e));
                    let v = evidence.entry(g.shown(&to.name).into_owned()).or_insert(e.evidence);
                    *v = (*v).min(e.evidence);
                }
            }
            let every: Vec<Value> = passes
                .iter()
                .map(|i| {
                    let s = &g.star_passes[*i];
                    if s.evidence > Evidence::NameMatch {
                        inputs.insert(s.from);
                    }
                    let (ns, name, _) = address(g, s.from);
                    json!({
                        "namespace": ns, "name": name, "except": left_out(g, s), "evidence": s.evidence,
                    })
                })
                .collect();
            let (ns, name, link) = address(g, target);
            let mut facets = json!({
                "sqlly_evidence": {
                    "_producer": PRODUCER,
                    "_schemaURL": OWN_SCHEMA,
                    "fields": evidence,
                    "nameMatches": guesses,
                    "allColumnsFrom": every,
                },
            });
            if !fields.is_empty() || !whole.is_empty() {
                facets["columnLineage"] = json!({
                    "_producer": PRODUCER,
                    "_schemaURL": FACET_SCHEMA,
                    "fields": fields
                        .into_iter()
                        .map(|(k, v)| (k, json!({ "inputFields": v })))
                        .collect::<serde_json::Map<_, _>>(),
                    "dataset": whole,
                });
            }
            if let Some((ns, name)) = link {
                facets["symlinks"] = json!({
                    "_producer": PRODUCER,
                    "_schemaURL": SYMLINK_SCHEMA,
                    "identifiers": [{ "namespace": ns, "name": name, "type": "LOCATION" }],
                });
            }
            let job_ns = p.item.as_ref().map_or_else(
                || "sqlly".to_string(),
                |k| format!("fabric://{}", k.workspace_id.to_lowercase()),
            );
            json!({
                "eventTime": event_time,
                "producer": PRODUCER,
                "schemaURL": EVENT_SCHEMA,
                "job": {
                    "namespace": job_ns,
                    "name": g.process_label(process),
                },
                "inputs": inputs
                    .into_iter()
                    .map(|d| {
                        let (ns, name, _) = address(g, d);
                        json!({ "namespace": ns, "name": name })
                    })
                    .collect::<Vec<_>>(),
                "outputs": [{ "namespace": ns, "name": name, "facets": facets }],
            })
        })
        .collect()
}

/// One event per line, as OpenLineage's file transport writes them.
pub fn openlineage_ndjson(g: &ColumnGraph, event_time: &str) -> String {
    let mut out = String::new();
    for e in openlineage(g, event_time) {
        out.push_str(&e.to_string());
        out.push('\n');
    }
    out
}
