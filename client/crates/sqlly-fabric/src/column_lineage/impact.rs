//! Questions about a finished graph: what depends on a column, and where a
//! column comes from.
//!
//! Dropping and renaming have the same consequences for code that names the
//! column, so one answer covers both. The answer never says a change is
//! safe: it lists what was found, what may be involved, what could not be
//! followed, and which items were not read.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::Serialize;

use super::graph::{
    Callee, ColumnGraph, DatasetId, DatasetKind, Evidence, NodeId, NodeKind, ProcessId,
    ProcessKind, UnknownReason, Usage,
};
use super::net;

/// What happens to something when the column goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// It names the column, or depends on something that stops working.
    Breaks,
    /// It takes every column (`SELECT *`): it keeps running and loses this
    /// one, or fails where the target still expects it.
    Changes,
    /// It keeps working on data that is no longer refreshed.
    Stale,
}

impl Effect {
    pub const ALL: [Effect; 3] = [Effect::Breaks, Effect::Changes, Effect::Stale];

    pub fn id(self) -> &'static str {
        match self {
            Effect::Breaks => "breaks",
            Effect::Changes => "changes",
            Effect::Stale => "stale",
        }
    }
}

/// One link of a path, for "how do you know".
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
    pub from: String,
    pub to: String,
    pub process: String,
    pub path: String,
    pub line: u32,
    pub evidence: Evidence,
    pub usage: Option<Usage>,
    pub expression: String,
    #[serde(skip)]
    pub by: ProcessId,
}

/// Something that reads the column, directly or through others.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Hit {
    pub effect: Effect,
    pub kind: ProcessKind,
    /// `SalesWarehouse › dbo.vw_sales`
    pub label: String,
    pub path: String,
    pub line: u32,
    /// The column it reads.
    pub reads: String,
    /// It reads the column asked about itself, not something derived from it.
    pub direct: bool,
    /// The weakest link between the column and this.
    pub evidence: Evidence,
    pub usage: Option<Usage>,
    /// Tables that stop being refreshed when this fails.
    pub stops_refreshing: Vec<String>,
    /// How the column gets here.
    pub steps: Vec<Step>,
    /// Links left out of the middle of a long path.
    pub steps_omitted: usize,
    #[serde(skip)]
    pub process: ProcessId,
}

/// A column, measure or visual reached from the one asked about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Reached {
    pub label: String,
    pub kind: NodeKind,
    pub effect: Option<Effect>,
    pub evidence: Evidence,
    pub usage: Usage,
    pub hops: u32,
    /// Nothing upstream of it was found (only for sources).
    pub origin: bool,
    pub steps: Vec<Step>,
    /// Links left out of the middle of a long path.
    pub steps_omitted: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Open {
    pub reason: UnknownReason,
    pub label: String,
    pub path: String,
    pub line: u32,
    pub subject: String,
    /// Places this row stands for; more than one when an item's mentions are
    /// put together.
    pub count: usize,
    /// Where they are, as `path:line`, when there is more than one.
    pub places: Vec<String>,
    /// Keeps rows apart that only differ in what is hidden.
    #[serde(skip)]
    pub(super) same: u64,
}

/// How much of what could hold lineage was read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Coverage {
    pub inspected: usize,
    pub total: usize,
    /// `(item, reason)`; the reason is empty when it was never requested.
    pub not_read: Vec<(String, String)>,
    /// Places in the whole graph that could not be followed.
    pub unknowns: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Impact {
    pub table: String,
    pub column: String,
    /// A definition or a catalog lists the column. When false the column is
    /// only known from code that names it, or not at all.
    pub listed: bool,
    /// The column is listed, or its name is written somewhere in what was
    /// read. When false it is most likely misspelled.
    pub named: bool,
    pub hits: Vec<Hit>,
    pub columns: Vec<Reached>,
    /// Reached only through a name match; not part of `hits`.
    pub possible: Vec<Hit>,
    /// Unfollowed code that may involve the column.
    pub open: Vec<Open>,
    /// Unfollowed code that names neither the column nor its table.
    pub elsewhere: Vec<Open>,
    pub coverage: Coverage,
    /// Why all values in the code are hidden, when the masking rules could
    /// not be read.
    pub masking_note: Option<String>,
}

impl Impact {
    pub fn count(&self, effect: Effect) -> usize {
        self.hits.iter().filter(|h| h.effect == effect).count()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Sources {
    pub table: String,
    pub column: String,
    pub named: bool,
    pub columns: Vec<Reached>,
    pub possible: Vec<Reached>,
    pub open: Vec<Open>,
    pub elsewhere: Vec<Open>,
    pub coverage: Coverage,
    pub masking_note: Option<String>,
}

/// Why a typed table and column did not name one column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskError {
    NoTable(String),
    /// The name fits several tables; these are their full names.
    ManyTables(String, Vec<String>),
    /// The table's columns are all known and this is not one of them.
    NoColumn {
        table: String,
        column: String,
        columns: Vec<String>,
    },
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AskError::NoTable(t) => {
                write!(
                    f,
                    "No table, view or model table named {t} was found in what was read."
                )
            }
            AskError::ManyTables(t, all) => write!(
                f,
                "{t} could be any of these; add the item name, as in Item.schema.table: {}",
                all.join("; ")
            ),
            AskError::NoColumn {
                table,
                column,
                columns,
            } => write!(
                f,
                "{table} has no column {column}. Its columns are: {}",
                columns.join(", ")
            ),
        }
    }
}

impl std::error::Error for AskError {}

/// The one column a typed table and column name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub dataset: DatasetId,
    pub column: String,
}

pub fn target(g: &ColumnGraph, table: &str, column: &str) -> Result<Target, AskError> {
    let found = g.find_datasets(table);
    let dataset = match found.as_slice() {
        [] => return Err(AskError::NoTable(table.trim().to_string())),
        [one] => *one,
        many => {
            let mut labels: Vec<String> = many.iter().map(|d| g.dataset_label(*d)).collect();
            labels.sort();
            return Err(AskError::ManyTables(table.trim().to_string(), labels));
        }
    };
    // A stand-in has brackets of its own.
    let typed = match g.unshown(column.trim()) {
        name if name != column.trim() => name.to_string(),
        _ => super::graph::split_name(column).pop().unwrap_or_default(),
    };
    if let Some(n) = g.find_column(dataset, &typed) {
        return Ok(Target {
            dataset,
            column: g.nodes[n as usize].name.clone(),
        });
    }
    let typed = g.shown(&typed).into_owned();
    if let Some(known) = &g.datasets[dataset as usize].known {
        return Err(AskError::NoColumn {
            table: g.dataset_label(dataset),
            column: typed,
            columns: known
                .iter()
                .map(|n| g.shown(&g.nodes[*n as usize].name).into_owned())
                .collect(),
        });
    }
    Ok(Target {
        dataset,
        column: typed,
    })
}

/// A column the walk has reached. Star passes reach columns the graph has no
/// node for, so these are named, not numbered.
#[derive(Clone, Debug)]
struct Stop {
    dataset: DatasetId,
    name: String,
    kind: NodeKind,
    node: Option<NodeId>,
    effect: Effect,
    evidence: Evidence,
    usage: Usage,
    hops: u32,
    /// The stop before, and the link from it.
    from: Option<(usize, Link)>,
}

#[derive(Clone, Copy, Debug)]
struct Link {
    process: ProcessId,
    line: u32,
    evidence: Evidence,
    usage: Usage,
    edge: Option<usize>,
}

/// Adjacency of a graph, built once per question.
struct Index<'g> {
    g: &'g ColumnGraph,
    out: HashMap<NodeId, Vec<usize>>,
    into: HashMap<NodeId, Vec<usize>>,
    uses: HashMap<NodeId, Vec<usize>>,
    passes_from: HashMap<DatasetId, Vec<usize>>,
    passes_to: HashMap<DatasetId, Vec<usize>>,
    named: HashMap<(DatasetId, NodeKind, String), NodeId>,
    members: HashMap<DatasetId, Vec<NodeId>>,
    writes: HashMap<ProcessId, BTreeSet<DatasetId>>,
}

impl<'g> Index<'g> {
    fn new(g: &'g ColumnGraph) -> Self {
        let mut ix = Index {
            g,
            out: HashMap::new(),
            into: HashMap::new(),
            uses: HashMap::new(),
            passes_from: HashMap::new(),
            passes_to: HashMap::new(),
            named: HashMap::new(),
            members: HashMap::new(),
            writes: HashMap::new(),
        };
        for (i, e) in g.edges.iter().enumerate() {
            ix.out.entry(e.from).or_default().push(i);
            ix.into.entry(e.to).or_default().push(i);
            ix.writes
                .entry(e.process)
                .or_default()
                .insert(g.nodes[e.to as usize].dataset);
        }
        for (i, u) in g.uses.iter().enumerate() {
            ix.uses.entry(u.node).or_default().push(i);
        }
        for (i, p) in g.star_passes.iter().enumerate() {
            ix.passes_from.entry(p.from).or_default().push(i);
            ix.passes_to.entry(p.to).or_default().push(i);
            ix.writes.entry(p.process).or_default().insert(p.to);
        }
        for (i, n) in g.nodes.iter().enumerate() {
            let id = i as NodeId;
            ix.named
                .entry((n.dataset, n.kind, n.name.to_lowercase()))
                .or_insert(id);
            ix.members.entry(n.dataset).or_default().push(id);
        }
        ix
    }

    fn node(&self, dataset: DatasetId, name: &str) -> Option<NodeId> {
        let lower = name.to_lowercase();
        [NodeKind::Column, NodeKind::Measure]
            .into_iter()
            .find_map(|k| self.named.get(&(dataset, k, lower.clone())).copied())
    }

    fn label(&self, s: &Stop) -> String {
        match s.node {
            Some(n) => self.g.node_label(n),
            None => format!(
                "{} \u{203a} {}",
                self.g.dataset_label(s.dataset),
                self.g.shown(&s.name)
            ),
        }
    }

    /// The links to a stop, and how many were left out of the middle: a
    /// path per row of a deep chain would grow with the square of its depth.
    fn steps(&self, stops: &[Stop], mut at: usize) -> (Vec<Step>, usize) {
        let mut path = Vec::new();
        while let Some((prev, link)) = &stops[at].from {
            path.push((*prev, at, *link));
            at = *prev;
        }
        path.reverse();
        let omitted = path.len().saturating_sub(MAX_STEPS);
        if omitted > 0 {
            path.drain(MAX_STEPS / 2..MAX_STEPS / 2 + omitted);
        }
        let steps = path
            .into_iter()
            .map(|(from, to, link)| {
                let p = &self.g.processes[link.process as usize];
                Step {
                    from: self.label(&stops[from]),
                    to: self.label(&stops[to]),
                    process: self.g.process_label(link.process),
                    path: p.path.clone(),
                    line: link.line,
                    evidence: link.evidence,
                    usage: Some(link.usage),
                    expression: link
                        .edge
                        .map(|e| self.g.edges[e].expression.clone())
                        .unwrap_or_default(),
                    by: link.process,
                }
            })
            .collect();
        (steps, omitted)
    }
}

/// Links shown of one path: the first and the last ten.
const MAX_STEPS: usize = 20;

/// How a process reacts when a column it reads goes away.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// It is the dataset: a view, a table function, a dataflow query.
    Dataset(DatasetId),
    /// It is one measure, rule or visual, and breaks with it.
    Own,
    /// It runs, and fails.
    Job,
}

fn shape(g: &ColumnGraph, p: ProcessId) -> Shape {
    let process = &g.processes[p as usize];
    match (process.kind, process.defines) {
        (ProcessKind::View | ProcessKind::Function | ProcessKind::Dataflow, Some(d)) => {
            Shape::Dataset(d)
        }
        (
            ProcessKind::ModelTable
            | ProcessKind::Measure
            | ProcessKind::CalculatedColumn
            | ProcessKind::SecurityRule
            | ProcessKind::Relationship
            | ProcessKind::Visual
            | ProcessKind::Shortcut,
            _,
        ) => Shape::Own,
        _ => Shape::Job,
    }
}

/// How a process was reached: the worst effect, the stop it reads, and how.
#[derive(Clone, Copy)]
struct Reach {
    effect: Effect,
    at: usize,
    evidence: Evidence,
    usage: Option<Usage>,
    line: u32,
}

/// What one process does with a column.
#[derive(Default)]
struct Reads {
    /// Line, and whether it is only named by `*`.
    named: Option<(u32, bool)>,
    edges: Vec<usize>,
    passes: Vec<usize>,
}

struct Walk<'g, 'i> {
    ix: &'i Index<'g>,
    /// Follow name matches too.
    guesses: bool,
    stops: Vec<Stop>,
    seen: HashMap<(DatasetId, NodeKind, String), usize>,
    queue: VecDeque<usize>,
    hits: BTreeMap<ProcessId, Reach>,
    broken: BTreeSet<DatasetId>,
}

impl Walk<'_, '_> {
    fn stop(&mut self, s: Stop) {
        let key = (s.dataset, s.kind, s.name.to_lowercase());
        match self.seen.get(&key) {
            Some(at) if self.stops[*at].effect <= s.effect => {}
            Some(at) => {
                // Worse news than before: walk on from here again. A route
                // that leads through this very column is not a route to it.
                let at = *at;
                let mut back = s.from;
                while let Some((i, _)) = back
                    && i != at
                {
                    back = self.stops[i].from;
                }
                if back.is_some() {
                    self.stops[at].effect = s.effect;
                } else {
                    self.stops[at] = s;
                }
                self.queue.push_back(at);
            }
            None => {
                self.seen.insert(key, self.stops.len());
                self.queue.push_back(self.stops.len());
                self.stops.push(s);
            }
        }
    }

    fn reach(&mut self, from: usize, to: NodeId, effect: Effect, link: Link) {
        let n = &self.ix.g.nodes[to as usize];
        self.stop(Stop {
            dataset: n.dataset,
            name: n.name.clone(),
            kind: n.kind,
            node: Some(to),
            effect,
            evidence: self.stops[from].evidence.min(link.evidence),
            usage: self.stops[from].usage.after(link.usage),
            hops: self.stops[from].hops + 1,
            from: Some((from, link)),
        });
    }

    fn hit(
        &mut self,
        p: ProcessId,
        effect: Effect,
        at: usize,
        evidence: Evidence,
        usage: Option<Usage>,
        line: u32,
    ) {
        let evidence = evidence.min(self.stops[at].evidence);
        let new = Reach {
            effect,
            at,
            evidence,
            usage,
            line,
        };
        match self.hits.get(&p) {
            Some(old) if old.effect <= effect => {}
            _ => {
                self.hits.insert(p, new);
            }
        }
    }

    fn run(&mut self) {
        while let Some(at) = self.queue.pop_front() {
            let s = self.stops[at].clone();
            if s.kind == NodeKind::Rows {
                continue;
            }
            match s.effect {
                Effect::Breaks | Effect::Changes => self.gone(at, &s),
                Effect::Stale => self.stale(at, &s),
            }
        }
    }

    /// Everything one process does with a column: whether it is named, and
    /// the links it makes from it.
    fn readers(&self, s: &Stop) -> BTreeMap<ProcessId, Reads> {
        let g = self.ix.g;
        let mut by: BTreeMap<ProcessId, Reads> = BTreeMap::new();
        if let Some(n) = s.node {
            for u in self.ix.uses.get(&n).into_iter().flatten() {
                let u = &g.uses[*u];
                by.entry(u.process).or_default().named = Some((u.line, u.star));
            }
            for e in self.ix.out.get(&n).into_iter().flatten() {
                if self.guesses || g.edges[*e].evidence > Evidence::NameMatch {
                    by.entry(g.edges[*e].process).or_default().edges.push(*e);
                }
            }
        }
        if s.kind == NodeKind::Column {
            let lower = s.name.to_lowercase();
            for i in self.ix.passes_from.get(&s.dataset).into_iter().flatten() {
                let p = &g.star_passes[*i];
                if !p.except.contains(&lower) && (self.guesses || p.evidence > Evidence::NameMatch)
                {
                    by.entry(p.process).or_default().passes.push(*i);
                }
            }
            // `SELECT *` over a table whose columns nothing lists reads this
            // one too, unless the same code leaves it out.
            let rows = self
                .ix
                .named
                .get(&(s.dataset, NodeKind::Rows, String::new()));
            for u in rows.and_then(|n| self.ix.uses.get(n)).into_iter().flatten() {
                let u = &g.uses[*u];
                let left_out = self
                    .ix
                    .passes_from
                    .get(&s.dataset)
                    .into_iter()
                    .flatten()
                    .map(|i| &g.star_passes[*i])
                    .any(|p| p.process == u.process && p.except.contains(&lower))
                    || g.left_out
                        .get(&(u.node, u.process))
                        .is_some_and(|names| names.contains(&lower));
                if u.star && !left_out {
                    let reads = by.entry(u.process).or_default();
                    reads.named = reads.named.or(Some((u.line, true)));
                }
            }
        }
        by
    }

    fn pass(&mut self, at: usize, i: usize, effect: Effect) {
        let p = &self.ix.g.star_passes[i];
        let s = &self.stops[at];
        let link = Link {
            process: p.process,
            line: p.line,
            evidence: p.evidence,
            usage: Usage::Identity,
            edge: None,
        };
        let node = self.ix.node(p.to, &s.name);
        let next = Stop {
            dataset: p.to,
            name: s.name.clone(),
            kind: NodeKind::Column,
            node,
            effect,
            evidence: s.evidence.min(p.evidence),
            usage: s.usage,
            hops: s.hops + 1,
            from: Some((at, link)),
        };
        self.stop(next);
    }

    fn link(&self, e: usize) -> Link {
        let edge = &self.ix.g.edges[e];
        Link {
            process: edge.process,
            line: edge.line,
            evidence: edge.evidence,
            usage: edge.usage,
            edge: Some(e),
        }
    }

    fn gone(&mut self, at: usize, s: &Stop) {
        for (p, reads) in self.readers(s) {
            let Reads {
                named,
                edges,
                passes,
            } = reads;
            let g = self.ix.g;
            let guess = !edges.is_empty() || !passes.is_empty();
            // Named in code: certain. Known only through a link: as sure as
            // the link.
            let strongest = edges
                .iter()
                .map(|e| g.edges[*e].evidence)
                .chain(passes.iter().map(|i| g.star_passes[*i].evidence))
                .max();
            let evidence = match (named, strongest) {
                (_, Some(e)) => e,
                (Some(_), None) => Evidence::Parsed,
                (None, None) => continue,
            };
            let usage = edges.iter().map(|e| g.edges[*e].usage).min();
            let line = named.map(|(l, _)| l).unwrap_or_else(|| {
                edges
                    .first()
                    .map(|e| g.edges[*e].line)
                    .or_else(|| passes.first().map(|i| g.star_passes[*i].line))
                    .unwrap_or(1)
            });
            let star_only = match named {
                Some((_, star)) => star,
                None => edges.is_empty() && guess,
            };
            if star_only {
                self.hit(p, Effect::Changes, at, evidence, usage, line);
                let onward = match shape(g, p) {
                    Shape::Job => Effect::Stale,
                    _ => Effect::Changes,
                };
                for e in edges {
                    let link = self.link(e);
                    if link.usage.is_direct() {
                        self.reach(at, g.edges[e].to, onward, link);
                    }
                }
                for i in passes {
                    self.pass(at, i, onward);
                }
                continue;
            }
            self.hit(p, Effect::Breaks, at, evidence, usage, line);
            match shape(g, p) {
                Shape::Dataset(d) => {
                    for e in edges {
                        let link = self.link(e);
                        self.reach(at, g.edges[e].to, Effect::Breaks, link);
                    }
                    for i in passes {
                        self.pass(at, i, Effect::Breaks);
                    }
                    self.whole(at, d, p, line, evidence, usage);
                }
                Shape::Own => {
                    for e in edges {
                        let link = self.link(e);
                        self.reach(at, g.edges[e].to, Effect::Breaks, link);
                    }
                }
                Shape::Job => {
                    for e in edges {
                        let link = self.link(e);
                        if link.usage.is_direct() {
                            self.reach(at, g.edges[e].to, Effect::Stale, link);
                        }
                    }
                    for i in passes {
                        self.pass(at, i, Effect::Stale);
                    }
                }
            }
        }
    }

    /// A view that no longer compiles takes all of its columns with it.
    fn whole(
        &mut self,
        at: usize,
        d: DatasetId,
        p: ProcessId,
        line: u32,
        evidence: Evidence,
        usage: Option<Usage>,
    ) {
        if !self.broken.insert(d) {
            return;
        }
        let g = self.ix.g;
        let link = Link {
            process: p,
            line,
            evidence,
            usage: usage.unwrap_or(Usage::Filter),
            edge: None,
        };
        for n in self.ix.members.get(&d).cloned().unwrap_or_default() {
            if g.nodes[n as usize].kind != NodeKind::Rows {
                self.reach(at, n, Effect::Breaks, link);
            }
        }
        // `SELECT *` over it names no column of it, and fails all the same.
        for i in self.ix.passes_from.get(&d).cloned().unwrap_or_default() {
            let pass = &g.star_passes[i];
            if !self.guesses && pass.evidence == Evidence::NameMatch {
                continue;
            }
            self.hit(
                pass.process,
                Effect::Breaks,
                at,
                pass.evidence.min(evidence),
                None,
                pass.line,
            );
            if let Shape::Dataset(next) = shape(g, pass.process) {
                self.whole(
                    at,
                    next,
                    pass.process,
                    pass.line,
                    pass.evidence.min(evidence),
                    None,
                );
            }
        }
    }

    fn stale(&mut self, at: usize, s: &Stop) {
        for (p, reads) in self.readers(s) {
            let Reads {
                named,
                edges,
                passes,
            } = reads;
            let g = self.ix.g;
            let edges: Vec<usize> = edges
                .into_iter()
                .filter(|e| g.nodes[g.edges[*e].to as usize].kind != NodeKind::Rows)
                .collect();
            let evidence = edges
                .iter()
                .map(|e| g.edges[*e].evidence)
                .chain(passes.iter().map(|i| g.star_passes[*i].evidence))
                .max();
            let Some(evidence) = evidence else { continue };
            let line = named
                .map(|(l, _)| l)
                .or_else(|| edges.first().map(|e| g.edges[*e].line))
                .unwrap_or(1);
            let usage = edges.iter().map(|e| g.edges[*e].usage).min();
            self.hit(p, Effect::Stale, at, evidence, usage, line);
            for e in edges {
                let link = self.link(e);
                self.reach(at, g.edges[e].to, Effect::Stale, link);
            }
            for i in passes {
                self.pass(at, i, Effect::Stale);
            }
        }
    }

    /// Whatever runs a job that fails, fails with it.
    fn callers(&mut self) {
        let g = self.ix.g;
        let mut queue: Vec<ProcessId> = self
            .hits
            .iter()
            .filter(|(p, h)| h.effect == Effect::Breaks && shape(g, **p) == Shape::Job)
            .map(|(p, _)| *p)
            .collect();
        let items: HashMap<_, u32> = g
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| (&it.key, i as u32))
            .collect();
        while let Some(p) = queue.pop() {
            let Some(old) = self.hits.get(&p).copied() else {
                continue;
            };
            let item = g.processes[p as usize]
                .item
                .as_ref()
                .and_then(|k| items.get(k).copied());
            for c in &g.calls {
                let runs = match c.callee {
                    Callee::Process(q) => q == p,
                    Callee::Item(i) => Some(i) == item,
                };
                if runs
                    && c.caller != p
                    && self
                        .hits
                        .get(&c.caller)
                        .is_none_or(|h| h.effect != Effect::Breaks)
                {
                    let line = g.processes[c.caller as usize].line;
                    self.hits.insert(
                        c.caller,
                        Reach {
                            effect: Effect::Breaks,
                            usage: None,
                            line,
                            ..old
                        },
                    );
                    queue.push(c.caller);
                }
            }
        }
    }
}

impl<'g> Index<'g> {
    fn walk(&self, start: Stop, guesses: bool) -> Walk<'g, '_> {
        let mut w = Walk {
            ix: self,
            guesses,
            stops: Vec::new(),
            seen: HashMap::new(),
            queue: VecDeque::new(),
            hits: BTreeMap::new(),
            broken: BTreeSet::new(),
        };
        w.stop(start);
        w.run();
        w.callers();
        w
    }

    fn hits(&self, w: &Walk<'_, '_>) -> Vec<Hit> {
        let g = self.g;
        let mut out: Vec<Hit> = w
            .hits
            .iter()
            .map(|(p, r)| {
                let process = &g.processes[*p as usize];
                let at = r.at;
                let stops_refreshing = match (r.effect, shape(g, *p)) {
                    (Effect::Breaks, Shape::Job) => self
                        .writes
                        .get(p)
                        .into_iter()
                        .flatten()
                        .map(|d| g.dataset_label(*d))
                        .collect(),
                    _ => Vec::new(),
                };
                let (steps, steps_omitted) = self.steps(&w.stops, at);
                Hit {
                    effect: r.effect,
                    kind: process.kind,
                    label: g.process_label(*p),
                    path: process.path.clone(),
                    line: r.line,
                    reads: self.label(&w.stops[at]),
                    direct: at == 0,
                    evidence: r.evidence,
                    usage: r.usage,
                    stops_refreshing,
                    steps,
                    steps_omitted,
                    process: *p,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            (a.effect, !a.direct, a.kind, &a.label, a.line)
                .cmp(&(b.effect, !b.direct, b.kind, &b.label, b.line))
        });
        out
    }

    fn open(&self, i: usize) -> Open {
        let u = &self.g.unknowns[i];
        Open {
            reason: u.reason,
            label: self.g.process_label(u.process),
            path: self.g.processes[u.process as usize].path.clone(),
            line: u.line,
            subject: u.subject.clone(),
            count: 1,
            places: Vec::new(),
            same: self.g.unknown_number(i),
        }
    }

    /// The same, and it names the column where the code is cut before it.
    fn open_on(&self, i: usize, column: &str) -> Open {
        let mut row = self.open(i);
        let name = self.g.shown(column);
        if self.g.unknowns[i].mentions.contains(&column.to_lowercase())
            && !row.subject.to_lowercase().contains(&name.to_lowercase())
        {
            row.subject.push_str(" \u{2026} ");
            row.subject.push_str(&name);
        }
        row
    }
}

pub fn coverage(g: &ColumnGraph) -> Coverage {
    let mut not_read: Vec<(String, String)> = g
        .not_read
        .iter()
        .map(|n| {
            let name = g
                .item(&n.item)
                .map_or_else(|| n.item.item_id.clone(), super::graph::GraphItem::label);
            (name, n.reason.clone())
        })
        .collect();
    not_read.extend(g.unlisted.iter().cloned());
    not_read.sort();
    Coverage {
        inspected: g.inspected.len(),
        total: g.inspected.len() + g.not_read.len(),
        not_read,
        unknowns: g.unknowns.len(),
        truncated: g.truncated,
    }
}

fn start(ix: &Index<'_>, t: &Target) -> Stop {
    let node = ix.node(t.dataset, &t.column);
    Stop {
        dataset: t.dataset,
        name: t.column.clone(),
        kind: node.map_or(NodeKind::Column, |n| ix.g.nodes[n as usize].kind),
        node,
        effect: Effect::Breaks,
        evidence: Evidence::Observed,
        usage: Usage::Identity,
        hops: 0,
        from: None,
    }
}

/// The column behind a stand-in, which is what the graph knows.
fn asked(g: &ColumnGraph, t: &Target) -> Target {
    Target {
        dataset: t.dataset,
        column: g.unshown(&t.column).to_string(),
    }
}

/// What depends on the column.
pub fn impact(g: &ColumnGraph, t: &Target) -> Impact {
    let t = &asked(g, t);
    let ix = Index::new(g);
    let sure = ix.walk(start(&ix, t), false);
    let loose = ix.walk(start(&ix, t), true);
    let hits = ix.hits(&sure);
    let certain: BTreeSet<ProcessId> = hits.iter().map(|h| h.process).collect();
    let possible: Vec<Hit> = ix
        .hits(&loose)
        .into_iter()
        .filter(|h| !certain.contains(&h.process))
        .collect();

    let mut columns: Vec<Reached> = sure
        .stops
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, s)| s.kind != NodeKind::Rows)
        .map(|(i, s)| {
            let (steps, steps_omitted) = ix.steps(&sure.stops, i);
            Reached {
                label: ix.label(s),
                kind: s.kind,
                effect: Some(s.effect),
                evidence: s.evidence,
                usage: s.usage,
                hops: s.hops,
                origin: false,
                steps,
                steps_omitted,
            }
        })
        .collect();
    columns.sort_by(|a, b| (a.effect, a.hops, &a.label).cmp(&(b.effect, b.hops, &b.label)));

    let own = ix.node(t.dataset, &t.column);
    let name = t.column.to_lowercase();
    let reached: BTreeSet<NodeId> = sure.stops.iter().filter_map(|s| s.node).collect();
    // Where the column has got to: table name to the names it has there.
    let mut places: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut tables: BTreeSet<DatasetId> = BTreeSet::new();
    for s in sure.stops.iter().filter(|s| s.kind == NodeKind::Column) {
        tables.insert(s.dataset);
        places
            .entry(g.datasets[s.dataset as usize].name.to_lowercase())
            .or_default()
            .insert(s.name.to_lowercase());
    }
    // Tables that may be one of these under this name in another place.
    let alike: BTreeSet<DatasetId> = (0..g.datasets.len() as DatasetId)
        .filter(|d| {
            let set = &g.datasets[*d as usize];
            let unsure =
                matches!(set.place, super::graph::Place::External(_)) || g.unsure.contains(d);
            unsure && !tables.contains(d) && places.contains_key(&set.name.to_lowercase())
        })
        .collect();
    let alike_node = |c: &NodeId| {
        let n = &g.nodes[*c as usize];
        alike.contains(&n.dataset)
            && (n.kind == NodeKind::Rows
                || places[&g.datasets[n.dataset as usize].name.to_lowercase()]
                    .contains(&n.name.to_lowercase()))
    };
    let relevant: BTreeSet<usize> = g
        .unknowns
        .iter()
        .enumerate()
        .filter(|(_, u)| {
            u.mentions.contains(&name)
                || u.tables.iter().any(|d| alike.contains(d))
                || u.candidates.iter().any(alike_node)
                || own.is_some_and(|n| u.candidates.contains(&n))
                || u.candidates.iter().any(|c| reached.contains(c))
                || u.tables.iter().any(|d| tables.contains(d))
                // Code that was not read and names the table may well read
                // the column: a `SELECT *` does not spell it out.
                || u.mentions.iter().any(|m| places.contains_key(m))
        })
        .map(|(i, _)| i)
        .chain(
            g.wild
                .iter()
                .filter(|w| tables.iter().any(|d| w.takes_in(&g.datasets[*d as usize])))
                .map(|w| w.unknown),
        )
        .collect();
    let mut open: Vec<Open> = relevant.iter().map(|i| ix.open_on(*i, &t.column)).collect();
    open.extend(namesakes(g, &places, &tables));
    open.sort_by(order);
    open.dedup();
    let rows = hits
        .iter()
        .chain(&possible)
        .map(|h| h.process)
        .chain(relevant.iter().map(|i| g.unknowns[*i].process));
    open.extend(net::unexplained(g, t, &tables, &relevant, rows));
    let known = g.datasets[t.dataset as usize].known.as_ref();
    let listed = own.is_some_and(|n| {
        g.nodes[n as usize].kind == NodeKind::Measure || known.is_some_and(|k| k.contains(&n))
    });
    let mut rest = unread_tables(g, &name, &tables, &places);
    rest.extend(elsewhere(&ix, &relevant));
    Impact {
        table: g.dataset_label(t.dataset),
        column: g.shown(&t.column).into_owned(),
        listed,
        named: listed || own.is_some() || g.texts.names(&t.column),
        hits,
        columns,
        possible,
        open,
        elsewhere: rest,
        coverage: coverage(g),
        masking_note: g.masking_note(),
    }
}

fn order(a: &Open, b: &Open) -> std::cmp::Ordering {
    (a.reason, &a.label, &a.path, a.line, &a.subject, a.same)
        .cmp(&(b.reason, &b.label, &b.path, b.line, &b.subject, b.same))
}

/// What else could not be followed. It names nothing asked about, but only a
/// person can say it has nothing to do with it.
fn elsewhere(ix: &Index<'_>, relevant: &BTreeSet<usize>) -> Vec<Open> {
    let mut out: Vec<Open> = (0..ix.g.unknowns.len())
        .filter(|i| !relevant.contains(i))
        .map(|i| ix.open(i))
        .collect();
    out.sort_by(order);
    out.dedup();
    out
}

/// Code that reads a table of the same name in a place no item was matched
/// to. It may be this very table, addressed by an ID the definitions do not
/// explain, so it is reported and never followed.
fn namesakes(
    g: &ColumnGraph,
    places: &BTreeMap<String, BTreeSet<String>>,
    reached: &BTreeSet<DatasetId>,
) -> Vec<Open> {
    let names = |d: DatasetId| {
        let set = &g.datasets[d as usize];
        // A schema nothing confirms may be a lakehouse that was not read.
        let unsure = matches!(set.place, super::graph::Place::External(_)) || g.unsure.contains(&d);
        if reached.contains(&d) || !unsure {
            return None;
        }
        places.get(&set.name.to_lowercase())
    };
    let mut readers: BTreeSet<(ProcessId, u32, DatasetId)> = BTreeSet::new();
    let named = g
        .edges
        .iter()
        .map(|e| (e.from, e.process, e.line))
        .chain(g.uses.iter().map(|u| (u.node, u.process, u.line)));
    for (node, process, line) in named {
        let n = &g.nodes[node as usize];
        if names(n.dataset).is_some_and(|c| c.contains(&n.name.to_lowercase())) {
            readers.insert((process, line, n.dataset));
        }
    }
    // `distinct()`, `union` and the like take every column.
    for u in g.uses.iter().filter(|u| u.star) {
        let n = &g.nodes[u.node as usize];
        if n.kind == NodeKind::Rows && names(n.dataset).is_some() {
            readers.insert((u.process, u.line, n.dataset));
        }
    }
    for p in &g.star_passes {
        if names(p.from).is_some_and(|c| c.iter().any(|n| !p.except.contains(n))) {
            readers.insert((p.process, p.line, p.from));
        }
    }
    readers
        .into_iter()
        .map(|(p, line, d)| Open {
            reason: UnknownReason::OutsideSource,
            label: g.process_label(p),
            path: g.processes[p as usize].path.clone(),
            line,
            subject: g.dataset_label(d),
            count: 1,
            places: Vec::new(),
            same: 0,
        })
        .collect()
}

/// Places named in one row of [`unread_tables`].
const PLACES: usize = 20;

/// Code that reads a column of this name from a table nobody read the
/// definition of: in a database that was not read, missing from the SQL of
/// its warehouse, or in a lakehouse whose shortcuts are not known. A synonym
/// or a shortcut can make it the very table asked about. One row per table.
fn unread_tables(
    g: &ColumnGraph,
    column: &str,
    reached: &BTreeSet<DatasetId>,
    places: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<Open> {
    use super::graph::Place;
    // Rows added to a table may go through its other name; a table the code
    // makes is a table of its own.
    let mut made: BTreeSet<DatasetId> = g.processes.iter().filter_map(|p| p.defines).collect();
    made.extend(&g.made);
    let unread = |id: DatasetId| {
        let d = &g.datasets[id as usize];
        if d.kind != DatasetKind::Table || reached.contains(&id) {
            return false;
        }
        let outside = match &d.place {
            Place::External(_) => true,
            Place::Item(k) => {
                // A catalog lists a shortcut's columns like any other
                // table's, so knowing them does not say it is not one.
                !made.contains(&id)
                    && (g.no_shortcuts.contains(k)
                        || d.known.is_none() && (g.unsure.contains(&id) || g.sql_read.contains(k)))
            }
        };
        // One of the same name as the table is already in the answer.
        let listed = matches!(d.place, Place::External(_)) || g.unsure.contains(&id);
        let namesake = places
            .get(&d.name.to_lowercase())
            .is_some_and(|c| c.contains(column));
        outside && !(listed && namesake)
    };
    let mut rows: BTreeMap<DatasetId, BTreeSet<(ProcessId, u32)>> = BTreeMap::new();
    let named = g
        .edges
        .iter()
        .flat_map(|e| [e.from, e.to].map(|n| (n, e.process, e.line)))
        .chain(g.uses.iter().map(|u| (u.node, u.process, u.line)));
    for (node, process, line) in named {
        let n = &g.nodes[node as usize];
        if n.kind == NodeKind::Column && n.name.to_lowercase() == column && unread(n.dataset) {
            rows.entry(n.dataset).or_default().insert((process, line));
        }
    }
    let mut out: Vec<Open> = rows
        .into_iter()
        .filter_map(|(d, at)| {
            let (process, line) = *at.first()?;
            let mut row = Open {
                reason: UnknownReason::UnreadTable,
                label: g.process_label(process),
                path: g.processes[process as usize].path.clone(),
                line,
                subject: format!("{}.{}", g.dataset_label(d), g.shown(column)),
                count: at.len(),
                places: Vec::new(),
                same: 0,
            };
            if at.len() > 1 {
                row.label = g.dataset_label(d);
                for (p, line) in &at {
                    let place = format!("{}:{line}", g.process_label(*p));
                    if row.places.len() < PLACES && row.places.last() != Some(&place) {
                        row.places.push(place);
                    }
                }
            }
            Some(row)
        })
        .collect();
    out.sort_by(order);
    out
}

/// Where the column comes from.
pub fn sources(g: &ColumnGraph, t: &Target) -> Sources {
    let t = &asked(g, t);
    let ix = Index::new(g);
    let sure = upstream(&ix, t, false);
    let loose = upstream(&ix, t, true);
    let found: BTreeSet<&String> = sure.0.iter().map(|r| &r.label).collect();
    let possible = loose
        .0
        .iter()
        .filter(|r| !found.contains(&r.label))
        .cloned()
        .collect();
    let relevant = sure.1;
    let mut open: Vec<Open> = relevant.iter().map(|i| ix.open(*i)).collect();
    open.sort_by(order);
    open.dedup();
    let rows = sure
        .0
        .iter()
        .flat_map(|r| r.steps.iter().map(|s| s.by))
        .chain(relevant.iter().map(|i| g.unknowns[*i].process));
    open.extend(net::unexplained(
        g,
        t,
        &BTreeSet::from([t.dataset]),
        &relevant,
        rows,
    ));
    Sources {
        table: g.dataset_label(t.dataset),
        column: g.shown(&t.column).into_owned(),
        named: ix.node(t.dataset, &t.column).is_some() || g.texts.names(&t.column),
        possible,
        open,
        elsewhere: elsewhere(&ix, &relevant),
        coverage: coverage(g),
        masking_note: g.masking_note(),
        columns: sure.0,
    }
}

fn upstream(ix: &Index<'_>, t: &Target, guesses: bool) -> (Vec<Reached>, BTreeSet<usize>) {
    let g = ix.g;
    let mut stops = vec![start(ix, t)];
    let mut seen: BTreeSet<(DatasetId, String)> =
        BTreeSet::from([(t.dataset, t.column.to_lowercase())]);
    let mut origins = BTreeSet::new();
    let mut at = 0;
    while at < stops.len() {
        let s = stops[at].clone();
        let mut next: Vec<Stop> = Vec::new();
        let mut add = |dataset, name: String, kind, node, link: Link| {
            next.push(Stop {
                dataset,
                name,
                kind,
                node,
                effect: Effect::Breaks,
                evidence: s.evidence.min(link.evidence),
                usage: link.usage.after(s.usage),
                hops: s.hops + 1,
                from: Some((at, link)),
            });
        };
        for e in s.node.and_then(|n| ix.into.get(&n)).into_iter().flatten() {
            let edge = &g.edges[*e];
            let from = &g.nodes[edge.from as usize];
            if from.kind == NodeKind::Rows || (!guesses && edge.evidence == Evidence::NameMatch) {
                continue;
            }
            add(
                from.dataset,
                from.name.clone(),
                from.kind,
                Some(edge.from),
                Link {
                    process: edge.process,
                    line: edge.line,
                    evidence: edge.evidence,
                    usage: edge.usage,
                    edge: Some(*e),
                },
            );
        }
        let lower = s.name.to_lowercase();
        let passes = ix.passes_to.get(&s.dataset).into_iter().flatten();
        for i in passes.filter(|_| s.kind == NodeKind::Column) {
            let p = &g.star_passes[*i];
            if p.except.contains(&lower) || (!guesses && p.evidence == Evidence::NameMatch) {
                continue;
            }
            add(
                p.from,
                s.name.clone(),
                NodeKind::Column,
                ix.node(p.from, &s.name),
                Link {
                    process: p.process,
                    line: p.line,
                    evidence: p.evidence,
                    usage: Usage::Identity,
                    edge: None,
                },
            );
        }
        if next.is_empty() {
            origins.insert(at);
        }
        for n in next {
            if seen.insert((n.dataset, n.name.to_lowercase())) {
                stops.push(n);
            }
        }
        at += 1;
    }
    let mut out: Vec<Reached> = stops
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, s)| {
            let (steps, steps_omitted) = ix.steps(&stops, i);
            Reached {
                label: ix.label(s),
                kind: s.kind,
                effect: None,
                evidence: s.evidence,
                usage: s.usage,
                hops: s.hops,
                origin: origins.contains(&i),
                steps,
                steps_omitted,
            }
        })
        .collect();
    out.sort_by(|a, b| (a.hops, a.usage, &a.label).cmp(&(b.hops, b.usage, &b.label)));

    // A gap in what fills one of these tables may hide another source.
    let names: BTreeMap<DatasetId, BTreeSet<String>> =
        stops.iter().fold(BTreeMap::new(), |mut m, s| {
            m.entry(s.dataset)
                .or_default()
                .insert(s.name.to_lowercase());
            m
        });
    let open = g
        .unknowns
        .iter()
        .enumerate()
        .filter(|(_, u)| {
            let Some(target) = u.target else {
                // Code that was not read and names the table may fill it.
                return names.keys().any(|d| {
                    let table = g.datasets[*d as usize].name.to_lowercase();
                    u.mentions.contains(&table)
                });
            };
            let Some(here) = names.get(&target) else {
                return false;
            };
            let whole = u.candidates.is_empty() || !u.tables.is_empty();
            whole || here.iter().any(|n| u.mentions.contains(n))
        })
        .map(|(i, _)| i)
        .collect();
    (out, open)
}

/// Tables and views with the number of columns seen, for a picker.
pub fn tables(g: &ColumnGraph) -> Vec<(DatasetId, String)> {
    g.physical_datasets()
        .into_iter()
        .filter(|d| g.datasets[*d as usize].kind != DatasetKind::Report)
        .map(|d| (d, g.dataset_label(d)))
        .collect()
}
