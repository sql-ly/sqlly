//! The column graph: datasets, the columns they hold, the code that joins
//! them, and what could not be followed.
//!
//! Everything is interned so a large tenant stays small in memory. Names
//! match without regard to case (Spark SQL and DAX ignore it; a Fabric
//! warehouse that is case-sensitive only runs code that spells names right),
//! and the first spelling seen is kept for display.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::lit::{Bit, Lit};
use super::mentions::{ALL, Extent, SourceId, Texts};

use crate::model::{Item, ItemType, ResourceKey};

pub type DatasetId = u32;
pub type NodeId = u32;
pub type ProcessId = u32;

/// How a link is known. Ordered weakest first, so the weakest link of a path
/// is its minimum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// Only the names match. Never followed as fact.
    NameMatch,
    /// Read from code with a parser and resolved to one column.
    Parsed,
    /// A definition states the mapping in a structured field.
    Declared,
    /// A run reported it (an OpenLineage event).
    Observed,
}

impl Evidence {
    pub const ALL: [Evidence; 4] = [
        Evidence::Observed,
        Evidence::Declared,
        Evidence::Parsed,
        Evidence::NameMatch,
    ];

    /// The stable word used in JSON, CSV and Markdown.
    pub fn id(self) -> &'static str {
        match self {
            Evidence::NameMatch => "name_match",
            Evidence::Parsed => "parsed",
            Evidence::Declared => "declared",
            Evidence::Observed => "observed",
        }
    }
}

/// What the downstream side does with the column. The first three carry the
/// value; the rest only influence which rows or which branch is produced.
/// The names follow OpenLineage's transformation subtypes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Usage {
    Identity,
    Transformation,
    Aggregation,
    Join,
    GroupBy,
    Filter,
    Sort,
    Window,
    Conditional,
}

impl Usage {
    /// Whether the column's value reaches the output.
    pub fn is_direct(self) -> bool {
        self <= Usage::Aggregation
    }

    pub fn id(self) -> &'static str {
        match self {
            Usage::Identity => "identity",
            Usage::Transformation => "transformation",
            Usage::Aggregation => "aggregation",
            Usage::Join => "join",
            Usage::GroupBy => "group_by",
            Usage::Filter => "filter",
            Usage::Sort => "sort",
            Usage::Window => "window",
            Usage::Conditional => "conditional",
        }
    }

    /// `inner` feeds an expression used as `self`: the result of the two.
    pub fn after(self, inner: Usage) -> Usage {
        match (self.is_direct(), inner.is_direct()) {
            (true, true) => self.max(inner),
            (true, false) => inner,
            _ => self,
        }
    }
}

/// Where a dataset lives.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    /// A Fabric item SQLly listed.
    Item(ResourceKey),
    /// Anything else, named as the code names it.
    External(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetKind {
    Table,
    View,
    File,
    ModelTable,
    Report,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dataset {
    pub place: Place,
    /// Empty for files, model tables and reports.
    pub schema: String,
    pub name: String,
    pub kind: DatasetKind,
    /// The complete column list, in order, when a catalog, a Delta log or a
    /// definition stated it.
    pub known: Option<Vec<NodeId>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Column,
    Measure,
    Visual,
    /// A row-level or object-level security rule.
    SecurityRule,
    Relationship,
    /// Which rows the dataset holds, rather than one column's value.
    Rows,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub dataset: DatasetId,
    pub name: String,
    pub kind: NodeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessKind {
    View,
    Procedure,
    Function,
    Notebook,
    Copy,
    Script,
    Pipeline,
    Dataflow,
    Shortcut,
    ModelTable,
    Measure,
    CalculatedColumn,
    SecurityRule,
    Relationship,
    Visual,
    /// A run reported through OpenLineage.
    Run,
}

/// One piece of code or configuration that reads or writes columns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    pub item: Option<ResourceKey>,
    pub kind: ProcessKind,
    pub name: String,
    /// Definition part the code came from, empty for a catalog read.
    pub path: String,
    /// 1-based line where it starts.
    pub line: u32,
    /// The dataset this code *is*: a view or a measure's table stops working
    /// with it, where a job's target only stops being refreshed.
    pub defines: Option<DatasetId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub from: NodeId,
    pub to: NodeId,
    pub usage: Usage,
    pub evidence: Evidence,
    pub process: ProcessId,
    pub line: u32,
    /// The code that computes the value, shortened; empty for a plain copy.
    pub expression: String,
}

/// Code that names a column, whether or not the column reaches an output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ColumnUse {
    pub node: NodeId,
    pub process: ProcessId,
    pub line: u32,
    /// Named only through `SELECT *` or its equivalent.
    pub star: bool,
}

/// `from.*` lands in `to` under the same names. Kept as one record when the
/// column list of `from` is not known, so a trace can still follow a column
/// by name without inventing a list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StarPass {
    pub from: DatasetId,
    pub to: DatasetId,
    /// Lowercase names that do not pass (dropped, renamed or replaced).
    pub except: BTreeSet<String>,
    pub evidence: Evidence,
    pub process: ProcessId,
    pub line: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    /// SQL or Python text is built while it runs.
    Dynamic,
    /// The statement could not be parsed.
    NotParsed,
    /// The name could belong to more than one source.
    Ambiguous,
    /// No source holds a column of that name.
    ColumnNotFound,
    /// The columns of a source are not known, and the code needs them.
    ColumnsNotKnown,
    /// An operation this reader does not follow.
    NotFollowed,
    /// Points at something outside the items read.
    OutsideSource,
    /// The definition is there but may not be read (no VIEW DEFINITION
    /// permission, or an encrypted module).
    NotReadable,
    /// A limit stopped the read.
    Limit,
    /// The column's name is written here, and nothing read explains it.
    Mentioned,
    /// The table is named here, and nothing read says what is done with it.
    TableMentioned,
    /// The name is written here in comments and nowhere else unexplained.
    OnlyInComments,
    /// A column of that name is read here from a table whose definition was
    /// not read, so it may be the same table under another name.
    UnreadTable,
}

impl UnknownReason {
    pub const ALL: [UnknownReason; 13] = [
        UnknownReason::Dynamic,
        UnknownReason::NotParsed,
        UnknownReason::Ambiguous,
        UnknownReason::ColumnNotFound,
        UnknownReason::ColumnsNotKnown,
        UnknownReason::NotFollowed,
        UnknownReason::OutsideSource,
        UnknownReason::NotReadable,
        UnknownReason::Limit,
        UnknownReason::Mentioned,
        UnknownReason::TableMentioned,
        UnknownReason::OnlyInComments,
        UnknownReason::UnreadTable,
    ];

    pub fn id(self) -> &'static str {
        match self {
            UnknownReason::Dynamic => "dynamic",
            UnknownReason::NotParsed => "not_parsed",
            UnknownReason::Ambiguous => "ambiguous",
            UnknownReason::ColumnNotFound => "column_not_found",
            UnknownReason::ColumnsNotKnown => "columns_not_known",
            UnknownReason::NotFollowed => "not_followed",
            UnknownReason::OutsideSource => "outside_source",
            UnknownReason::NotReadable => "not_readable",
            UnknownReason::Limit => "limit",
            UnknownReason::Mentioned => "mentioned",
            UnknownReason::TableMentioned => "table_mentioned",
            UnknownReason::OnlyInComments => "only_in_comments",
            UnknownReason::UnreadTable => "unread_table",
        }
    }
}

/// Something the reader saw and refused to guess about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unknown {
    pub process: ProcessId,
    pub line: u32,
    pub reason: UnknownReason,
    /// The code or name in question, shortened. Shown as code, never
    /// translated.
    pub subject: String,
    /// Columns it may refer to, when the candidates are known.
    pub candidates: Vec<NodeId>,
    /// Tables whose columns are involved without being known.
    pub tables: Vec<DatasetId>,
    /// Lowercase identifiers in the unread text, so a trace can tell whether
    /// the gap mentions the column asked about.
    pub mentions: BTreeSet<String>,
    /// The dataset whose source this leaves open.
    pub target: Option<DatasetId>,
}

/// One piece of code runs another (a pipeline runs a notebook, a procedure
/// calls a procedure).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Call {
    pub caller: ProcessId,
    pub callee: Callee,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Callee {
    Process(ProcessId),
    /// Index into [`ColumnGraph::items`]: every process of that item.
    Item(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphItem {
    pub key: ResourceKey,
    pub item_type: ItemType,
    pub name: String,
    /// Its workspace's name, or its ID.
    pub workspace: String,
    /// Another workspace has an item of this name: say which one is meant.
    pub shared_name: bool,
}

impl GraphItem {
    /// `GoldLakehouse`, or `Sales [Dev] › GoldLakehouse` when the name alone
    /// fits several workspaces.
    pub fn label(&self) -> String {
        if self.shared_name {
            format!("{} \u{203a} {}", self.workspace, self.name)
        } else {
            self.name.clone()
        }
    }
}

/// An item whose code was not read, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotRead {
    pub item: ResourceKey,
    pub reason: String,
}

/// A path that stands for several tables, or for files below one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WildPath {
    /// The row that says so.
    pub unknown: usize,
    /// `None` when it is not known which item the path is in.
    pub place: Option<Place>,
    /// The parts below `Tables/`, lowercase.
    pub parts: Vec<String>,
}

impl WildPath {
    /// Whether the path may take in this table.
    pub fn takes_in(&self, d: &Dataset) -> bool {
        if d.kind == DatasetKind::File {
            return false;
        }
        let here = match &self.place {
            Some(place @ Place::Item(_)) => d.place == *place,
            // An item nobody matched may be any of them.
            Some(Place::External(_)) | None => true,
        };
        let is = |i: usize, name: &str| {
            self.parts
                .get(i)
                .is_none_or(|p| glob(p, &name.to_lowercase()))
        };
        // `Tables/orders/…` where a lakehouse has no schemas, and
        // `Tables/dbo/orders/…` where it has them.
        here && (is(0, &d.name) && d.schema.eq_ignore_ascii_case("dbo")
            || is(0, &d.schema) && is(1, &d.name))
    }
}

/// `ord*`, `{orders,returns}`, `order?`, `[a-m]*`: what Spark and Python take.
/// Both sides are lowercase.
pub fn glob(pattern: &str, name: &str) -> bool {
    let mut left = 64;
    either_way(pattern, name, &mut left)
}

/// Spells out the first `{a,b}` and tries each. A pattern with too many of
/// them counts as a match.
fn either_way(pattern: &str, name: &str, left: &mut usize) -> bool {
    if *left == 0 {
        return true;
    }
    *left -= 1;
    let Some(from) = pattern.find('{') else {
        return wildcard(pattern, name);
    };
    let mut depth = 0;
    let mut cuts = vec![from];
    for (i, c) in pattern.char_indices().skip_while(|(i, _)| *i < from) {
        match c {
            '{' => depth += 1,
            ',' if depth == 1 => cuts.push(i),
            '}' => {
                depth -= 1;
                if depth == 0 {
                    cuts.push(i);
                    return cuts.windows(2).any(|w| {
                        let one = &pattern[w[0] + 1..w[1]];
                        let whole = format!("{}{one}{}", &pattern[..from], &pattern[i + 1..]);
                        either_way(&whole, name, left)
                    });
                }
            }
            _ => {}
        }
    }
    // Never closed: nobody can say.
    true
}

fn wildcard(pattern: &str, name: &str) -> bool {
    let mut p: Vec<char> = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        // One of a set counts as any character.
        p.push(if c == '[' && chars.by_ref().any(|c| c == ']') {
            '?'
        } else {
            c
        });
    }
    let n: Vec<char> = name.chars().collect();
    let (mut i, mut j) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while j < n.len() {
        if p.get(i) == Some(&'*') {
            back = Some((i, j));
            i += 1;
        } else if p.get(i).is_some_and(|c| *c == '?' || *c == n[j]) {
            i += 1;
            j += 1;
        } else if let Some((star, at)) = back {
            back = Some((star, at + 1));
            (i, j) = (star + 1, at + 1);
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnGraph {
    /// Sorted by key.
    pub items: Vec<GraphItem>,
    pub datasets: Vec<Dataset>,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub uses: Vec<ColumnUse>,
    pub star_passes: Vec<StarPass>,
    pub processes: Vec<Process>,
    pub calls: Vec<Call>,
    pub unknowns: Vec<Unknown>,
    /// Items whose code was read.
    pub inspected: BTreeSet<ResourceKey>,
    /// Items that can hold column lineage and were not read.
    pub not_read: Vec<NotRead>,
    /// Workspaces whose items could not be listed, and why.
    pub unlisted: Vec<(String, String)>,
    /// A limit was reached: the graph is incomplete.
    pub truncated: bool,
    /// Tables whose place was read from code that could mean another one.
    pub unsure: BTreeSet<DatasetId>,
    /// Paths that stand for several tables.
    pub wild: Vec<WildPath>,
    /// Stores whose SQL was read: every table and view they have is known.
    pub sql_read: BTreeSet<ResourceKey>,
    /// Tables that code which was read makes, whole.
    pub made: BTreeSet<DatasetId>,
    /// Lakehouses whose list of shortcuts was not there to read.
    pub no_shortcuts: BTreeSet<ResourceKey>,
    /// Columns a star over a table's rows does not take, by code.
    #[serde(skip)]
    pub left_out: BTreeMap<(NodeId, ProcessId), BTreeSet<String>>,
    /// The text behind the graph, to find names nothing here explains.
    #[serde(skip)]
    pub texts: Texts,
    /// Values that pivots turned into column names.
    #[serde(skip)]
    pub pivots: Vec<super::hide::Pivot>,
    /// Which values the code quoted from it goes without.
    #[serde(skip)]
    pub hidden: super::hide::Hidden,
}

impl ColumnGraph {
    pub fn item(&self, key: &ResourceKey) -> Option<&GraphItem> {
        self.items
            .binary_search_by(|i| i.key.cmp(key))
            .ok()
            .map(|at| &self.items[at])
    }

    /// How to show where a table lives; see [`GraphItem::label`].
    pub fn place_label(&self, place: &Place) -> String {
        match place {
            Place::Item(key) => self
                .item(key)
                .map(GraphItem::label)
                .unwrap_or_else(|| key.item_id.clone()),
            Place::External(text) => text.clone(),
        }
    }

    /// `GoldLakehouse` for an item, the external text otherwise.
    pub fn place_name(&self, place: &Place) -> String {
        match place {
            Place::Item(key) => self
                .item(key)
                .map(|i| i.name.clone())
                .unwrap_or_else(|| key.item_id.clone()),
            Place::External(text) => text.clone(),
        }
    }

    /// `dbo.orders`, or just the name where there is no schema.
    pub fn table_name(&self, id: DatasetId) -> String {
        let d = &self.datasets[id as usize];
        if d.schema.is_empty() {
            d.name.clone()
        } else {
            format!("{}.{}", d.schema, d.name)
        }
    }

    /// `GoldLakehouse › dbo.orders`.
    pub fn dataset_label(&self, id: DatasetId) -> String {
        let d = &self.datasets[id as usize];
        let place = self.place_label(&d.place);
        if place == d.name || place.is_empty() {
            self.table_name(id)
        } else {
            format!("{place} \u{203a} {}", self.table_name(id))
        }
    }

    pub fn node_label(&self, id: NodeId) -> String {
        let n = &self.nodes[id as usize];
        let ds = self.dataset_label(n.dataset);
        match n.kind {
            NodeKind::Rows => ds,
            NodeKind::Measure => format!("{ds} \u{203a} [{}]", n.name),
            _ => format!("{ds} \u{203a} {}", self.shown(&n.name)),
        }
    }

    pub fn process_label(&self, id: ProcessId) -> String {
        let p = &self.processes[id as usize];
        let item = p
            .item
            .as_ref()
            .and_then(|k| self.item(k))
            .map(|i| (i.name.as_str(), i.label()));
        let label = match item {
            Some((name, item)) if name != p.name && !p.name.is_empty() => {
                format!("{item} \u{203a} {}", p.name)
            }
            Some((_, item)) => item,
            None => p.name.clone(),
        };
        self.shown_label(label)
    }

    /// Tables and views a user can ask about, in display order.
    pub fn physical_datasets(&self) -> Vec<DatasetId> {
        let mut out: Vec<DatasetId> = (0..self.datasets.len() as DatasetId)
            .filter(|id| {
                matches!(
                    self.datasets[*id as usize].kind,
                    DatasetKind::Table | DatasetKind::View | DatasetKind::ModelTable
                )
            })
            .collect();
        out.sort_by_cached_key(|id| self.dataset_label(*id).to_lowercase());
        out
    }

    /// The columns of a dataset the graph has seen, known list first and in
    /// its own order.
    pub fn columns_of(&self, id: DatasetId) -> Vec<NodeId> {
        let known = self.datasets[id as usize].known.clone().unwrap_or_default();
        let seen: HashSet<NodeId> = known.iter().copied().collect();
        let mut rest: Vec<NodeId> = (0..self.nodes.len() as NodeId)
            .filter(|n| {
                let node = &self.nodes[*n as usize];
                node.dataset == id
                    && matches!(node.kind, NodeKind::Column | NodeKind::Measure)
                    && !seen.contains(n)
            })
            .collect();
        rest.sort_by_key(|n| self.nodes[*n as usize].name.to_lowercase());
        known.into_iter().chain(rest).collect()
    }

    /// Finds the tables a typed name can mean: `orders`, `dbo.orders` or
    /// `GoldLakehouse.dbo.orders`, with `[ ]`, `` ` `` or `"` quoting, a
    /// workspace in front, or a label as shown (`GoldLakehouse › dbo.orders`).
    /// More than one answer is for the caller to report, never to pick from.
    pub fn find_datasets(&self, typed: &str) -> Vec<DatasetId> {
        let parts = if let Some((places, table)) = typed.rsplit_once('\u{203a}') {
            let mut parts: Vec<String> = places
                .split('\u{203a}')
                .map(|p| p.trim().to_string())
                .collect();
            let table = split_name(table);
            // A model table has no schema.
            if table.len() < 2 {
                parts.push(String::new());
            }
            parts.extend(table);
            parts
        } else {
            split_name(typed)
        };
        let Some(name) = parts.last().map(|s| s.to_lowercase()) else {
            return Vec::new();
        };
        let schema = parts
            .len()
            .checked_sub(2)
            .and_then(|i| parts.get(i))
            .map(|s| s.to_lowercase());
        let place = parts
            .len()
            .checked_sub(3)
            .and_then(|i| parts.get(i))
            .map(|s| s.to_lowercase());
        let workspace = parts
            .len()
            .checked_sub(4)
            .and_then(|i| parts.get(i))
            .map(|s| s.to_lowercase());
        (0..self.datasets.len() as DatasetId)
            .filter(|id| {
                let d = &self.datasets[*id as usize];
                if let Some(w) = &workspace
                    && !matches!(&d.place, Place::Item(k)
                        if self.item(k).is_some_and(|i| i.workspace.to_lowercase() == *w))
                {
                    return false;
                }
                if d.name.to_lowercase() != name || d.kind == DatasetKind::Report {
                    return false;
                }
                let own_place = self.place_name(&d.place).to_lowercase();
                match (&place, &schema) {
                    (Some(p), Some(s)) => d.schema.to_lowercase() == *s && own_place == *p,
                    (None, Some(s)) => d.schema.to_lowercase() == *s || (own_place == *s),
                    _ => true,
                }
            })
            .collect()
    }

    pub fn find_column(&self, dataset: DatasetId, name: &str) -> Option<NodeId> {
        let name = name.trim().to_lowercase();
        (0..self.nodes.len() as NodeId).find(|n| {
            let node = &self.nodes[*n as usize];
            node.dataset == dataset
                && matches!(node.kind, NodeKind::Column | NodeKind::Measure)
                && node.name.to_lowercase() == name
        })
    }
}

/// Splits a dotted name, honouring `[a.b]`, `` `a.b` `` and `"a.b"`.
pub fn split_name(typed: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut close: Option<char> = None;
    let mut chars = typed.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match close {
            Some(end) if c == end => {
                if chars.peek() == Some(&end) {
                    cur.push(end);
                    chars.next();
                } else {
                    close = None;
                }
            }
            Some(_) => cur.push(c),
            None => match c {
                '[' => close = Some(']'),
                '`' => close = Some('`'),
                '"' => close = Some('"'),
                '.' => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            },
        }
    }
    out.push(cur);
    out.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Bounds for one build. The defaults suit a workspace of a few thousand
/// items; reaching one marks the graph truncated and says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Definition text read per item, all parts together.
    pub item_bytes: usize,
    pub edges: usize,
    pub nodes: usize,
    pub unknowns: usize,
    /// Statements read per definition.
    pub statements: usize,
    /// Columns looked at per item, counted each time. A script that widens a
    /// large table a thousand times stops here, not when memory runs out.
    pub work: usize,
    /// Definition text kept for searching, all items together.
    pub text_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            item_bytes: 8 * 1024 * 1024,
            edges: 500_000,
            nodes: 300_000,
            unknowns: 20_000,
            statements: 5_000,
            work: 50_000_000,
            text_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Which of several places on a line is meant, so that one name resolved
/// there does not speak for the same name next to it.
#[derive(Clone, Copy, Debug)]
pub enum Site {
    /// Every place of the name in the part being read: the reader looked at
    /// all of them.
    All,
    /// Another place than any before.
    Next,
    /// Not known, so nothing is explained by it.
    Unknown,
    /// The place at this column of the line.
    Col(u32),
    /// The place with this number in the part being read.
    Id(u32),
}

impl Site {
    pub fn id(self, line: u32) -> u32 {
        match self {
            Self::All | Self::Next | Self::Unknown => ALL,
            Self::Col(col) => ((line << 12) | col.min(4095)) & (AUTO - 1),
            Self::Id(id) => id & (AUTO - 1),
        }
    }
}

/// Site numbers handed out by count start here.
const AUTO: u32 = 1 << 31;

/// A value put together from literals of the file.
#[derive(Clone, Debug)]
pub struct Written {
    bits: Vec<Bit>,
    /// Character each line starts at, for SQL text. Empty for a name.
    lines: Vec<u32>,
    /// What the lines of the SQL text count from.
    base: u32,
}

impl Written {
    pub fn name(lit: &Lit) -> Option<Self> {
        (!lit.bits().is_empty()).then(|| Self {
            bits: lit.bits().to_vec(),
            lines: Vec::new(),
            base: 0,
        })
    }

    /// It is one name, not SQL text.
    pub fn is_name(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn sql(lit: &Lit, base: u32) -> Option<Self> {
        let mut out = Self::name(lit)?;
        out.base = base;
        out.lines = std::iter::once(0)
            .chain(
                lit.chars()
                    .enumerate()
                    .filter(|(_, c)| *c == '\n')
                    .map(|(i, _)| i as u32 + 1),
            )
            .collect();
        Some(out)
    }

    /// Where a column of a line of the SQL text was written.
    fn at(&self, texts: &Texts, source: SourceId, line: u32, site: Site) -> Vec<(Range<u32>, u32)> {
        let nth = line.saturating_sub(self.base).max(1) as usize - 1;
        let start = self.lines.get(nth).or(self.lines.last());
        let at = start.copied().unwrap_or(0);
        let col = match site {
            Site::Col(col) => col.max(1) - 1,
            _ => 0,
        };
        let at = at + col;
        let n = self.bits.partition_point(|b| b.from <= at).max(1) - 1;
        let bit = self.bits[n];
        let range = if bit.plain && bit.fixed.is_none() {
            let first = self.lines.partition_point(|l| *l <= bit.from).max(1) - 1;
            texts.sources[source as usize].line(bit.line + nth.saturating_sub(first) as u32)
        } else {
            texts.bit(source, &bit)
        };
        vec![(range, bit.site + (at - bit.from.min(at)))]
    }
}

/// Builds a [`ColumnGraph`]. Readers go through it so names, limits and
/// duplicates are handled in one place.
pub struct Builder {
    pub graph: ColumnGraph,
    pub limits: Limits,
    datasets: HashMap<(Place, String, String), DatasetId>,
    nodes: HashMap<(DatasetId, NodeKind, String), NodeId>,
    edges: HashMap<(NodeId, NodeId, Usage, ProcessId), usize>,
    uses: HashMap<(NodeId, ProcessId), usize>,
    passes: HashSet<(DatasetId, DatasetId, ProcessId, BTreeSet<String>)>,
    calls: HashSet<Call>,
    items_by_id: HashMap<String, ResourceKey>,
    items_by_name: HashMap<(String, String), Vec<ResourceKey>>,
    item_types: HashMap<ResourceKey, ItemType>,
    workspace_names: HashMap<String, Vec<String>>,
    worked: usize,
    text_kept: usize,
    /// Schemas of a lakehouse that are shortcuts, lowercase, with where they
    /// lead.
    schema_shortcuts: HashMap<(ResourceKey, String), (Place, String, ProcessId)>,
    /// What is being read now, when a line does not say it well.
    pub extent: Option<Extent>,
    /// The value being read, when it was put together from literals: a name a
    /// variable carries, or SQL text.
    pub written: Option<Written>,
    sites: u32,
    bare: BTreeSet<(ProcessId, DatasetId, u32)>,
    /// `(item, who runs it, the current lakehouse there)`.
    runs: BTreeSet<(ResourceKey, ResourceKey, Option<Place>)>,
}

impl Builder {
    /// Keeps the text of one definition part for the search that follows the
    /// reading. `false` when there is no room left for it.
    pub fn keep_text(&mut self, item: &ResourceKey, path: &str, text: &str) -> Option<SourceId> {
        if self.text_kept.saturating_add(text.len()) > self.limits.text_bytes
            || u32::try_from(text.len()).is_err()
        {
            self.graph.truncated = true;
            self.graph.texts.missing = true;
            return None;
        }
        self.text_kept += text.len();
        Some(self.graph.texts.add(item.clone(), path, text.into()))
    }

    /// `name`, written at `line` of the code `process` reads, is explained:
    /// it was resolved to something. One call explains one place, `site`.
    pub fn saw(&mut self, process: ProcessId, name: &str, line: u32, site: Site) {
        self.mark(process, name, line, site, true);
    }

    /// `name` was read from something unknown at this place, whatever else it
    /// was resolved to there.
    pub fn missed(&mut self, process: ProcessId, name: &str, line: u32, site: Site) {
        self.mark(process, name, line, site, false);
    }

    fn mark(&mut self, process: ProcessId, name: &str, line: u32, site: Site, known: bool) {
        let Some(source) = self.graph.texts.source_of(process) else {
            return;
        };
        let texts = &self.graph.texts;
        let mut at: Vec<(Range<u32>, u32)> = Vec::new();
        match &self.written {
            Some(w) if w.is_name() => {
                at.extend(w.bits.iter().map(|b| (texts.bit(source, b), b.site)));
            }
            _ if matches!(site, Site::Unknown) => return,
            Some(w) => at.extend(w.at(texts, source, line, site)),
            None => {
                let id = match site {
                    Site::Next => {
                        self.sites = (self.sites + 1) & (AUTO - 1);
                        AUTO | self.sites
                    }
                    site => site.id(line),
                };
                at.push((texts.place(source, line, self.extent), id));
            }
        }
        for (range, id) in at {
            self.graph.texts.mark(source, name, range, id, known);
        }
    }

    /// Runs `f` while `what` is the value being read.
    pub fn reading<R>(&mut self, what: Option<Written>, f: impl FnOnce(&mut Self) -> R) -> R {
        let before = std::mem::replace(&mut self.written, what);
        let out = f(self);
        self.written = before;
        out
    }

    /// Lines `from` to `to` of what `process` reads, as one piece.
    pub fn piece(&self, process: ProcessId, from: u32, to: u32) -> Option<Extent> {
        let texts = &self.graph.texts;
        let s = &texts.sources[texts.source_of(process)? as usize];
        Some(Extent {
            from: s.line(from).start,
            to: s.line(to.max(from)).end,
            exact: false,
        })
    }

    /// Code opens tables and needs no column of them, such as a row count.
    pub fn settled(&mut self, process: ProcessId, datasets: impl IntoIterator<Item = DatasetId>) {
        let settled = &mut self.graph.texts.settled;
        settled.extend(datasets.into_iter().map(|d| (process, d)));
    }

    /// Code opens a table. If nothing more comes of it, that is said.
    pub fn touch(&mut self, process: ProcessId, dataset: DatasetId, line: u32) {
        self.graph.texts.touches.insert((process, dataset, line));
    }

    /// Unknown `unknown` also speaks for these lines.
    pub fn cover(&mut self, process: ProcessId, unknown: usize, from: u32, to: u32) {
        let texts = &mut self.graph.texts;
        if let Some(source) = texts.source_of(process) {
            let s = &texts.sources[source as usize];
            let at = s.line(from).start..s.line(to.max(from)).end;
            texts.cover(source, at, unknown);
        }
    }

    /// The source `process` was read from.
    pub fn source(&self, process: ProcessId) -> Option<SourceId> {
        self.graph.texts.source_of(process)
    }

    /// Unknown `unknown` speaks for every file of an item.
    pub fn cover_item(&mut self, item: &ResourceKey, unknown: usize) {
        let texts = &mut self.graph.texts;
        for i in 0..texts.sources.len() {
            if texts.sources[i].item == *item {
                let to = texts.sources[i].text.len() as u32 + 1;
                texts.cover(i as SourceId, 0..to, unknown);
            }
        }
    }

    /// Runs `f` with the part being read set to `extent`.
    pub fn within<R>(&mut self, extent: Option<Extent>, f: impl FnOnce(&mut Self) -> R) -> R {
        let before = std::mem::replace(&mut self.extent, extent);
        let out = f(self);
        self.extent = before;
        out
    }

    /// Counts columns looked at.
    pub fn work(&mut self, columns: usize) {
        self.worked = self.worked.saturating_add(columns + 1);
    }

    /// Starts the count again for the next item.
    pub fn next_item(&mut self) {
        self.worked = 0;
    }

    /// Whether a limit stops the code being read now. Reaching one item's
    /// limit does not stop the next item.
    pub fn full(&mut self) -> bool {
        let full = self.worked > self.limits.work
            || self.graph.nodes.len() > self.limits.nodes
            || self.graph.edges.len() >= self.limits.edges;
        self.graph.truncated |= full;
        full
    }

    /// `workspaces` are `(id, display name)`.
    pub fn new(items: &[Item], workspaces: &[(String, String)], limits: Limits) -> Self {
        let mut b = Self {
            graph: ColumnGraph::default(),
            limits,
            datasets: HashMap::new(),
            nodes: HashMap::new(),
            edges: HashMap::new(),
            uses: HashMap::new(),
            passes: HashSet::new(),
            calls: HashSet::new(),
            items_by_id: HashMap::new(),
            items_by_name: HashMap::new(),
            item_types: HashMap::new(),
            workspace_names: HashMap::new(),
            worked: 0,
            text_kept: 0,
            schema_shortcuts: HashMap::new(),
            bare: BTreeSet::new(),
            runs: BTreeSet::new(),
            extent: None,
            written: None,
            sites: 0,
        };
        for item in items {
            b.items_by_id
                .insert(item.key.item_id.to_lowercase(), item.key.clone());
            b.items_by_name
                .entry((
                    item.key.workspace_id.to_lowercase(),
                    item.display_name.to_lowercase(),
                ))
                .or_default()
                .push(item.key.clone());
            b.item_types
                .insert(item.key.clone(), item.item_type.clone());
        }
        let mut homes: HashMap<String, HashSet<&str>> = HashMap::new();
        for item in items {
            homes
                .entry(item.display_name.to_lowercase())
                .or_default()
                .insert(&item.key.workspace_id);
        }
        b.graph.items = items
            .iter()
            .map(|item| GraphItem {
                key: item.key.clone(),
                item_type: item.item_type.clone(),
                name: item.display_name.clone(),
                workspace: workspaces
                    .iter()
                    .find(|(id, _)| id.eq_ignore_ascii_case(&item.key.workspace_id))
                    .map_or_else(|| item.key.workspace_id.clone(), |(_, name)| name.clone()),
                shared_name: homes
                    .get(&item.display_name.to_lowercase())
                    .is_some_and(|w| w.len() > 1),
            })
            .collect();
        b.graph.items.sort_by(|a, b| a.key.cmp(&b.key));
        b.graph.items.dedup_by(|a, b| a.key == b.key);
        for (id, name) in workspaces {
            b.workspace_names
                .entry(name.to_lowercase())
                .or_default()
                .push(id.clone());
        }
        b
    }

    /// Records that `id` names `key` too: a definition said so (a notebook
    /// names its default lakehouse by ID and by name), or the user mapped it.
    pub fn alias_item(&mut self, id: &str, key: &ResourceKey) {
        self.items_by_id
            .entry(id.trim().to_lowercase())
            .or_insert_with(|| key.clone());
    }

    /// The item a GUID names, folded onto the item that owns the tables.
    pub fn item_by_id(&self, id: &str) -> Option<ResourceKey> {
        let key = self.items_by_id.get(&id.trim().to_lowercase())?;
        Some(self.canonical(key))
    }

    pub fn item_type(&self, key: &ResourceKey) -> Option<&ItemType> {
        self.item_types.get(key)
    }

    /// The one item of that name in a workspace that holds tables. Fabric
    /// addresses a lakehouse or warehouse by name in T-SQL and Spark, so this
    /// is an address, not a guess; two items answering to it is no answer.
    pub fn store_by_name(&self, workspace_id: &str, name: &str) -> Option<ResourceKey> {
        let hits = self
            .items_by_name
            .get(&(workspace_id.to_lowercase(), name.trim().to_lowercase()))?;
        let stores: BTreeSet<ResourceKey> = hits
            .iter()
            .filter(|k| self.item_types.get(*k).is_some_and(holds_tables))
            .map(|k| self.canonical(k))
            .collect();
        match stores.len() {
            1 => stores.into_iter().next(),
            _ => None,
        }
    }

    pub fn item_by_name_and_type(
        &self,
        workspace_id: &str,
        name: &str,
        wanted: &ItemType,
    ) -> Option<ResourceKey> {
        let hits = self
            .items_by_name
            .get(&(workspace_id.to_lowercase(), name.trim().to_lowercase()))?;
        let mut of_type = hits
            .iter()
            .filter(|k| self.item_types.get(*k) == Some(wanted));
        match (of_type.next(), of_type.next()) {
            (Some(k), None) => Some(k.clone()),
            _ => None,
        }
    }

    pub fn workspace_by_name(&self, name: &str) -> Option<String> {
        match self.workspace_names.get(&name.trim().to_lowercase()) {
            Some(ids) if ids.len() == 1 => Some(ids[0].clone()),
            _ => None,
        }
    }

    /// A SQL analytics endpoint serves the tables of the lakehouse, mirrored
    /// database or SQL database Fabric created it for, under the same name.
    pub fn canonical(&self, key: &ResourceKey) -> ResourceKey {
        if self.item_types.get(key) != Some(&ItemType::SqlEndpoint) {
            return key.clone();
        }
        let Some(name) = self.graph.item(key).map(|i| i.name.to_lowercase()) else {
            return key.clone();
        };
        let owners: Vec<&ResourceKey> = self
            .items_by_name
            .get(&(key.workspace_id.to_lowercase(), name))
            .into_iter()
            .flatten()
            .filter(|k| {
                matches!(
                    self.item_types.get(*k),
                    Some(ItemType::Lakehouse | ItemType::MirroredDatabase | ItemType::SqlDatabase)
                )
            })
            .collect();
        match owners.as_slice() {
            [one] => (*one).clone(),
            _ => key.clone(),
        }
    }

    pub fn is_store(&self, key: &ResourceKey) -> bool {
        self.item_types.get(key).is_some_and(holds_tables)
    }

    pub fn dataset(
        &mut self,
        place: Place,
        schema: &str,
        name: &str,
        kind: DatasetKind,
    ) -> DatasetId {
        let place = match place {
            Place::Item(k) => Place::Item(self.canonical(&k)),
            p => p,
        };
        let key = (place.clone(), schema.to_lowercase(), name.to_lowercase());
        if let Some(id) = self.datasets.get(&key) {
            if kind == DatasetKind::View {
                self.graph.datasets[*id as usize].kind = kind;
            }
            return *id;
        }
        let id = self.graph.datasets.len() as DatasetId;
        self.graph.datasets.push(Dataset {
            place,
            schema: schema.to_string(),
            name: name.to_string(),
            kind,
            known: None,
        });
        self.datasets.insert(key, id);
        if let Place::Item(item) = &self.graph.datasets[id as usize].place
            && !self.schema_shortcuts.is_empty()
            && let Some((place, theirs, process)) = self
                .schema_shortcuts
                .get(&(item.clone(), schema.to_lowercase()))
                .cloned()
        {
            // Two schemas that point at each other end at the first.
            self.schema_shortcuts.retain(|_, (_, _, p)| *p != process);
            let shortcut = (item.clone(), schema.to_lowercase());
            let from = self.dataset(place.clone(), &theirs, name, DatasetKind::Table);
            self.mirror(process, from, id);
            self.schema_shortcuts
                .insert(shortcut, (place, theirs, process));
        }
        id
    }

    pub fn schema_shortcut(
        &mut self,
        item: &ResourceKey,
        schema: &str,
        place: Place,
        theirs: &str,
        process: ProcessId,
    ) {
        self.schema_shortcuts.insert(
            (item.clone(), schema.to_lowercase()),
            (place, theirs.to_string(), process),
        );
    }

    /// `to` shows the very table `from`, column for column.
    pub fn mirror(&mut self, process: ProcessId, from: DatasetId, to: DatasetId) {
        self.graph.datasets[to as usize].kind = DatasetKind::View;
        if self.graph.processes[process as usize].defines.is_none() {
            self.graph.processes[process as usize].defines = Some(to);
        }
        if let Some(columns) = self.graph.datasets[from as usize].known.clone() {
            let names: Vec<String> = columns
                .iter()
                .map(|n| self.graph.nodes[*n as usize].name.clone())
                .collect();
            self.set_known(to, &names);
        }
        self.star_pass(StarPass {
            from,
            to,
            except: BTreeSet::new(),
            evidence: Evidence::Declared,
            process,
            line: 1,
        });
    }

    pub fn find_dataset(&self, place: &Place, schema: &str, name: &str) -> Option<DatasetId> {
        let place = match place {
            Place::Item(k) => Place::Item(self.canonical(k)),
            p => p.clone(),
        };
        self.datasets
            .get(&(place, schema.to_lowercase(), name.to_lowercase()))
            .copied()
    }

    /// Whether any dataset of the item uses this schema name.
    pub fn has_schema(&self, key: &ResourceKey, schema: &str) -> bool {
        let place = Place::Item(self.canonical(key));
        self.graph
            .datasets
            .iter()
            .any(|d| d.place == place && d.schema.eq_ignore_ascii_case(schema))
    }

    pub fn node(&mut self, dataset: DatasetId, kind: NodeKind, name: &str) -> NodeId {
        let key = (dataset, kind, name.to_lowercase());
        if let Some(id) = self.nodes.get(&key) {
            return *id;
        }
        let id = self.graph.nodes.len() as NodeId;
        self.graph.nodes.push(Node {
            dataset,
            name: name.to_string(),
            kind,
        });
        self.nodes.insert(key, id);
        if self.graph.nodes.len() > self.limits.nodes {
            self.graph.truncated = true;
        }
        id
    }

    pub fn column(&mut self, dataset: DatasetId, name: &str) -> NodeId {
        self.node(dataset, NodeKind::Column, name)
    }

    pub fn rows(&mut self, dataset: DatasetId) -> NodeId {
        self.node(dataset, NodeKind::Rows, "")
    }

    /// States the complete, ordered column list of a dataset. The first
    /// statement wins; names that differ only by case make the list unusable
    /// for lookups that ignore case, so it is not recorded.
    pub fn set_known(&mut self, dataset: DatasetId, columns: &[String]) {
        if self.graph.datasets[dataset as usize].known.is_some() || columns.is_empty() {
            return;
        }
        let distinct: HashSet<String> = columns.iter().map(|c| c.to_lowercase()).collect();
        if distinct.len() != columns.len() {
            return;
        }
        let ids = columns.iter().map(|c| self.column(dataset, c)).collect();
        self.graph.datasets[dataset as usize].known = Some(ids);
    }

    /// A column added to a list that is known.
    pub fn add_known(&mut self, dataset: DatasetId, column: &str) {
        let node = self.column(dataset, column);
        if let Some(known) = &mut self.graph.datasets[dataset as usize].known
            && !known.contains(&node)
        {
            known.push(node);
        }
    }

    pub fn process(&mut self, process: Process) -> ProcessId {
        let id = self.graph.processes.len() as ProcessId;
        if let Some(item) = &process.item
            && let Some(source) = self.graph.texts.find_source(item, &process.path)
        {
            self.graph.texts.bind(id, source);
        }
        self.graph.processes.push(process);
        id
    }

    /// Adds an edge. The same link found twice by one process is kept once,
    /// with the stronger evidence.
    pub fn edge(&mut self, edge: Edge) {
        if edge.from == edge.to {
            return;
        }
        let key = (edge.from, edge.to, edge.usage, edge.process);
        if let Some(ix) = self.edges.get(&key) {
            let kept = &mut self.graph.edges[*ix];
            kept.evidence = kept.evidence.max(edge.evidence);
            return;
        }
        if self.graph.edges.len() >= self.limits.edges {
            self.graph.truncated = true;
            return;
        }
        self.edges.insert(key, self.graph.edges.len());
        self.graph.edges.push(edge);
    }

    /// A star over a table whose columns are not known, without `except`.
    pub fn whole_use(
        &mut self,
        rows: NodeId,
        process: ProcessId,
        line: u32,
        except: &BTreeSet<String>,
    ) {
        let left_out = match self.uses.get(&(rows, process)) {
            None => Some(except.clone()),
            Some(_) => self
                .graph
                .left_out
                .get(&(rows, process))
                .map(|had| had & except),
        };
        self.column_use(rows, process, line, true);
        if let Some(names) = left_out.filter(|n| !n.is_empty()) {
            self.graph.left_out.insert((rows, process), names);
        }
    }

    pub fn column_use(&mut self, node: NodeId, process: ProcessId, line: u32, star: bool) {
        self.graph.left_out.remove(&(node, process));
        if let Some(ix) = self.uses.get(&(node, process)) {
            let kept = &mut self.graph.uses[*ix];
            if kept.star && !star {
                kept.star = false;
                kept.line = line;
            }
            return;
        }
        if self.graph.uses.len() >= self.limits.edges {
            self.graph.truncated = true;
            return;
        }
        self.uses.insert((node, process), self.graph.uses.len());
        self.graph.uses.push(ColumnUse {
            node,
            process,
            line,
            star,
        });
    }

    pub fn star_pass(&mut self, pass: StarPass) {
        let key = (pass.from, pass.to, pass.process, pass.except.clone());
        if self.graph.star_passes.len() >= self.limits.edges {
            self.graph.truncated = true;
            return;
        }
        if pass.from != pass.to && self.passes.insert(key) {
            self.graph.star_passes.push(pass);
        }
    }

    pub fn call(&mut self, caller: ProcessId, callee: Callee) {
        let call = Call { caller, callee };
        if self.calls.insert(call) {
            self.graph.calls.push(call);
        }
    }

    /// Notes which column names a pivot made from the values of a column.
    pub fn pivot(&mut self, pivot: super::hide::Pivot) {
        if !pivot.names.is_empty() {
            self.graph.pivots.push(pivot);
        }
    }

    /// Records a gap and returns its number.
    pub fn unknown(&mut self, mut unknown: Unknown) -> Option<usize> {
        let lines = unknown.subject.trim_end().matches('\n').count() as u32;
        unknown.subject = shorten(&unknown.subject);
        let repeat = self
            .graph
            .unknowns
            .iter()
            .enumerate()
            .rev()
            .take(256)
            .find(|(_, u)| {
                u.process == unknown.process
                    && u.reason == unknown.reason
                    && u.subject == unknown.subject
                    && u.line == unknown.line
            })
            .map(|(i, _)| i);
        let (process, line) = (unknown.process, unknown.line);
        let at = match repeat {
            // The same code read again may involve more.
            Some(at) => {
                let kept = &mut self.graph.unknowns[at];
                if kept.mentions != unknown.mentions {
                    kept.mentions.extend(unknown.mentions);
                }
                if kept.candidates != unknown.candidates {
                    kept.candidates.extend(unknown.candidates);
                    kept.candidates.sort_unstable();
                    kept.candidates.dedup();
                }
                if kept.tables != unknown.tables {
                    kept.tables.extend(unknown.tables);
                    kept.tables.sort_unstable();
                    kept.tables.dedup();
                }
                at
            }
            None if self.graph.unknowns.len() >= self.limits.unknowns => {
                self.graph.truncated = true;
                return None;
            }
            None => {
                self.graph.unknowns.push(unknown);
                self.graph.unknowns.len() - 1
            }
        };
        match self.extent.filter(|e| !e.exact) {
            Some(e) => {
                if let Some(source) = self.graph.texts.source_of(process) {
                    self.graph.texts.cover(source, e.from..e.to, at);
                }
            }
            None => self.cover(process, at, line, line + lines),
        }
        Some(at)
    }

    /// Unknown `unknown` is about every table the path takes in.
    pub fn wild(&mut self, unknown: usize, place: Option<Place>, parts: Vec<String>) {
        let place = place.map(|p| match p {
            Place::Item(k) => Place::Item(self.canonical(&k)),
            p => p,
        });
        let new = WildPath {
            unknown,
            place,
            parts,
        };
        if !self.graph.wild.contains(&new) {
            self.graph.wild.push(new);
        }
    }

    /// `dataset` was found by its name alone, in the lakehouse the code is
    /// attached to.
    pub fn bare(&mut self, process: ProcessId, dataset: DatasetId, line: u32) {
        self.bare.insert((process, dataset, line));
    }

    /// Notebook `caller` runs `item` as part of itself, with `store` as its
    /// current lakehouse.
    pub fn runs(&mut self, caller: ResourceKey, item: ResourceKey, home: Option<Place>) {
        self.runs.insert((item, caller, home));
    }

    /// Names in a notebook that others run with `%run` may mean tables of
    /// the lakehouse those are attached to.
    pub fn as_run(&mut self) {
        let runs = std::mem::take(&mut self.runs);
        let bare = std::mem::take(&mut self.bare);
        let mut by_item: BTreeMap<&ResourceKey, Vec<(&ResourceKey, &Option<Place>)>> =
            BTreeMap::new();
        for (item, caller, home) in &runs {
            by_item.entry(item).or_default().push((caller, home));
        }
        // Who runs an item, straight or through others.
        let mut homes: BTreeMap<ResourceKey, BTreeSet<Option<Place>>> = BTreeMap::new();
        for item in by_item.keys() {
            let mut seen: BTreeSet<&ResourceKey> = BTreeSet::from([*item]);
            let mut next = vec![*item];
            let of = homes.entry((*item).clone()).or_default();
            while let Some(now) = next.pop() {
                for (caller, home) in by_item.get(now).into_iter().flatten() {
                    of.insert((*home).clone());
                    if seen.insert(caller) {
                        next.push(caller);
                    }
                }
            }
        }
        for (process, dataset, line) in bare {
            let Some(item) = self.graph.processes[process as usize].item.clone() else {
                continue;
            };
            let d = self.graph.datasets[dataset as usize].clone();
            for home in homes.get(&item).into_iter().flatten() {
                if home.as_ref() == Some(&d.place) {
                    continue;
                }
                let there = home
                    .as_ref()
                    .and_then(|h| self.find_dataset(h, &d.schema, &d.name));
                let mentions = match home {
                    Some(_) => BTreeSet::new(),
                    None => BTreeSet::from([d.name.to_lowercase()]),
                };
                self.unknown(Unknown {
                    process,
                    line,
                    reason: UnknownReason::Ambiguous,
                    subject: d.name.clone(),
                    candidates: Vec::new(),
                    tables: there.into_iter().collect(),
                    mentions,
                    target: None,
                });
            }
        }
    }

    pub fn item_index(&self, key: &ResourceKey) -> Option<u32> {
        self.graph
            .items
            .iter()
            .position(|i| &i.key == key)
            .map(|i| i as u32)
    }

    pub fn finish(self) -> ColumnGraph {
        self.graph
    }
}

fn holds_tables(t: &ItemType) -> bool {
    matches!(
        t,
        ItemType::Lakehouse
            | ItemType::Warehouse
            | ItemType::SqlEndpoint
            | ItemType::SqlDatabase
            | ItemType::MirroredDatabase
    )
}

/// One line, at most 160 characters.
pub fn shorten(text: &str) -> String {
    const MAX: usize = 160;
    let mut out = String::new();
    let mut count = 0;
    // Stops reading once full: the text can be a whole notebook cell.
    for word in text.split_whitespace() {
        let gap = usize::from(count > 0);
        let room = MAX - count;
        let len = word.chars().take(room + 1).count();
        if gap + len > room {
            if gap == 1 && room > 0 {
                out.push(' ');
            }
            out.extend(word.chars().take(room.saturating_sub(gap + 1)));
            while out.chars().count() >= MAX {
                out.pop();
            }
            out.push('\u{2026}');
            return out;
        }
        if gap == 1 {
            out.push(' ');
        }
        out.push_str(word);
        count += gap + len;
    }
    out
}

const MAX_MENTIONS: usize = 1 << 16;

/// The identifiers in a piece of code, lowercased. Bounded far
/// above any real script, since a name left out could be the one asked about.
pub fn mentions(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut cur = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if c.is_alphanumeric() || c == '_' {
            cur.extend(c.to_lowercase());
        } else if !cur.is_empty() {
            let starts_with_digit = cur.starts_with(|c: char| c.is_ascii_digit());
            let word = std::mem::take(&mut cur);
            if !starts_with_digit && out.len() < MAX_MENTIONS {
                out.insert(word);
            }
        }
    }
    // `[Net Amount]` and friends: keep the spaced name whole as well.
    for (open, close) in [('[', ']'), ('`', '`'), ('"', '"'), ('\'', '\'')] {
        let mut rest = text;
        while let Some(at) = rest.find(open) {
            let after = &rest[at + open.len_utf8()..];
            let Some(end) = after.find(close) else { break };
            let name = &after[..end];
            if name.len() <= 128 && name.contains(' ') && out.len() < MAX_MENTIONS {
                out.insert(name.to_lowercase());
            }
            rest = &after[end + close.len_utf8()..];
        }
    }
    out
}

/// Number of unknowns per reason, for summaries.
pub fn unknown_counts(unknowns: &[Unknown]) -> BTreeMap<UnknownReason, usize> {
    let mut out = BTreeMap::new();
    for u in unknowns {
        *out.entry(u.reason).or_insert(0) += 1;
    }
    out
}
