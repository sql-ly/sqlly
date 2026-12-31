//! Keeps data values out of answers. Code holds them (`WHERE ssn = '…'`), and
//! an answer quotes code. What counts as private is decided outside this
//! crate, by the masking rules the rest of SQLly goes by.
//!
//! A quoted line says little about what its values belong to, so the code
//! around it decides: the statements between two `GO` lines, one notebook
//! cell, and for anything else the whole file.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;
use std::sync::Arc;

use regex::{Regex, RegexBuilder};

use super::graph::{
    ColumnGraph, DatasetId, DatasetKind, NodeId, NodeKind, Place, ProcessId, ProcessKind,
};
use super::mentions::{Source, SourceId};
use super::remarks::remarks_in;

/// A piece of code about to be shown, exported or sent.
pub struct Excerpt<'a> {
    pub text: &'a str,
    /// It has to do with a masked column, whether or not it names one.
    pub covered: bool,
    /// Any word of it can be a value, as in a comment or a text file.
    pub comment: bool,
    /// Lowercase names in the whole of the code this is a part of.
    pub words: &'a BTreeSet<String>,
    /// Whether a string is the name of a column, a table or an item.
    pub is_name: &'a dyn Fn(&str) -> bool,
}

/// The masking rules.
pub trait HideValues: Send + Sync {
    /// Whether a mask covers this column. `schema` may be empty.
    fn covers(&self, schema: &str, table: &str, column: &str) -> bool;
    /// Whether a text of any length names a masked column.
    fn touches(&self, text: &str) -> bool;
    /// The excerpt without secrets, and without values where it has to do
    /// with a masked column.
    fn excerpt(&self, excerpt: &Excerpt<'_>) -> String;
    /// The text without passwords, keys and tokens.
    fn secrets(&self, text: &str) -> String;
    /// Why every column counts as masked, when the rules could not be read.
    fn unreadable(&self) -> Option<&str> {
        None
    }
}

/// A pivot: values of `by` that became column names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pivot {
    pub process: ProcessId,
    pub line: u32,
    /// The column as the code names it, and what it was resolved to.
    pub by: String,
    pub of: Vec<NodeId>,
    /// `of` is not all there is to know about `by`.
    pub unsure: bool,
    pub names: Vec<String>,
}

/// The rules a graph was cleaned with, for the code it quotes later.
#[derive(Clone, Default)]
pub struct Hidden(Option<Arc<Rules>>);

struct Rules {
    by: Arc<dyn HideValues>,
    /// Lowercase names of everything in the graph.
    names: HashSet<String>,
    /// Statements that have to do with a masked column.
    places: HashSet<(ProcessId, u32)>,
    parts: HashMap<SourceId, Parts>,
    /// Some code is not at hand, so what stands around a line is not known.
    texts_missing: bool,
    /// What each unknown quoted before it was cleaned, as a number.
    raw: Vec<u64>,
    stand_ins: StandIns,
}

impl Rules {
    fn excerpt(
        &self,
        text: &str,
        covered: bool,
        comment: bool,
        words: &BTreeSet<String>,
    ) -> String {
        let shown = self.by.excerpt(&Excerpt {
            text,
            covered,
            comment,
            words,
            is_name: &|name| {
                let name = name.to_lowercase();
                self.names.contains(&name) && !self.stand_ins.of.contains_key(&name)
            },
        });
        self.stand_ins.in_text(shown)
    }

    /// Whether the code around `line` of `process` has to do with a masked
    /// column.
    fn covers(&self, g: &ColumnGraph, process: ProcessId, line: u32) -> bool {
        self.places.contains(&(process, line))
            || match g.texts.source_of(process) {
                Some(source) => {
                    let s = &g.texts.sources[source as usize];
                    let at = s.line(line).start;
                    let parts = &self.parts[&source];
                    // Not a line of this text: any of it may be meant.
                    let lost = at as usize >= s.text.len();
                    parts.part(at).covered || (lost && parts.list.iter().any(|p| p.covered))
                }
                // An event has no code around it.
                None => {
                    self.texts_missing && g.processes[process as usize].kind != ProcessKind::Run
                }
            }
    }
}

// ---- the code around a line ----------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A string can go over several lines.
    Code,
    /// Every string ends on its line.
    Json,
    /// Values stand without quotes.
    Prose,
}

struct Part {
    from: u32,
    covered: bool,
    /// Up to here every line has its quotes in pairs. After that a line may
    /// start inside a string.
    clear_to: u32,
}

struct Parts {
    kind: Kind,
    /// Never empty; the first starts at 0.
    list: Vec<Part>,
    /// Comments of more than one line, in order.
    remarks: Vec<Range<u32>>,
}

fn extension(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.rsplit_once('.')
        .map_or(String::new(), |(_, end)| end.to_ascii_lowercase())
}

impl Parts {
    fn of(s: &Source, by: &dyn HideValues) -> Self {
        let end = extension(&s.path);
        let kind = match end.as_str() {
            "sql" | "py" | "pq" | "m" | "tmdl" | "dax" | "kql" | "scala" | "r" | "cs" => Kind::Code,
            "json" | "bim" | "ipynb" | "pbir" | "platform" => Kind::Json,
            // Only the SQL of a view or procedure read from a catalog has no
            // path.
            _ if s.path.is_empty() => Kind::Code,
            _ => Kind::Prose,
        };
        let sql = s.path.is_empty() || end == "sql";
        let mut cuts = vec![0];
        let mut at = 0;
        for line in s.text.split_inclusive('\n') {
            let next = at + line.len() as u32;
            if sql && is_go(line) {
                cuts.push(next);
            } else if end == "py" && is_cell(line) && at > 0 {
                cuts.push(at);
            }
            at = next;
        }
        let list: Vec<Part> = cuts
            .iter()
            .enumerate()
            .map(|(i, from)| {
                let to = cuts.get(i + 1).copied().unwrap_or(s.text.len() as u32);
                let text = &s.text[*from as usize..to as usize];
                let mut clear_to = *from;
                for line in text.split_inclusive('\n') {
                    let odd = |quote: char| line.matches(quote).count() % 2 == 1;
                    clear_to += line.len() as u32;
                    if kind == Kind::Code && (odd('\'') || odd('"')) {
                        break;
                    }
                }
                if clear_to >= to {
                    clear_to = u32::MAX;
                }
                Part {
                    from: *from,
                    covered: by.touches(text),
                    clear_to,
                }
            })
            .collect();
        Self {
            kind,
            list,
            remarks: Vec::new(),
        }
    }

    fn index(&self, at: u32) -> usize {
        self.list.partition_point(|p| p.from <= at).max(1) - 1
    }

    fn part(&self, at: u32) -> &Part {
        &self.list[self.index(at)]
    }

    /// Whether any word of the line at `at` can be a value.
    fn is_loose(&self, line: &Range<u32>, text: &str) -> bool {
        // A model file sets these without quotes.
        const SETTINGS: &[&str] = &["annotation", "description", "extendedproperty", "///"];
        let start = text.trim_start().to_ascii_lowercase();
        self.kind == Kind::Prose
            || line.start >= self.part(line.start).clear_to
            || SETTINGS.iter().any(|s| start.starts_with(s))
            || self
                .remarks
                .iter()
                .any(|r| r.start < line.end && line.start < r.end)
    }
}

/// `GO`, which ends a batch, alone or with a count.
fn is_go(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words.next().is_some_and(|w| w.eq_ignore_ascii_case("go"))
        && words.all(|w| w.bytes().all(|b| b.is_ascii_digit()))
}

/// What Fabric writes above each cell of a notebook file.
fn is_cell(line: &str) -> bool {
    line.strip_prefix("# ").is_some_and(|l| {
        ["CELL", "MARKDOWN", "METADATA", "PARAMETERS CELL"]
            .iter()
            .any(|c| l.strip_prefix(c).is_some_and(|l| l.starts_with(" ***")))
    })
}

// ---- values that became names --------------------------------------------

/// `[masked 1]` for a value that a pivot made a column name. One value has
/// one stand-in everywhere, so the links of the graph stay what they are.
#[derive(Default)]
struct StandIns {
    /// By lowercase name.
    of: HashMap<String, String>,
    /// Finds any of them in a text. `None` when there are too many for that.
    find: Option<Regex>,
}

impl StandIns {
    fn new(names: Vec<&str>) -> Self {
        let mut of = HashMap::new();
        for name in names.iter().filter(|n| !n.trim().is_empty()) {
            let next = format!("[masked {}]", of.len() + 1);
            of.entry(name.to_lowercase()).or_insert(next);
        }
        // The longest first: `Ann Smith` before `Ann`.
        let mut all: Vec<&String> = of.keys().collect();
        all.sort_by_key(|n| std::cmp::Reverse(n.len()));
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let any: Vec<String> = all
            .iter()
            .map(|n| {
                let edge = |yes: bool| if yes { r"\b" } else { "" };
                let (from, to) = (edge(n.starts_with(is_word)), edge(n.ends_with(is_word)));
                format!("{from}{}{to}", regex::escape(n))
            })
            .collect();
        let find = RegexBuilder::new(&any.join("|"))
            .case_insensitive(true)
            .build()
            .ok();
        Self { of, find }
    }

    fn name<'n>(&self, name: &'n str) -> Cow<'n, str> {
        if self.of.is_empty() {
            return Cow::Borrowed(name);
        }
        match self.of.get(&name.to_lowercase()) {
            Some(own) => Cow::Owned(own.clone()),
            None => Cow::Borrowed(name),
        }
    }

    fn in_text(&self, text: String) -> String {
        if self.of.is_empty() || text.is_empty() {
            return text;
        }
        let Some(find) = &self.find else {
            return "[masked]".into();
        };
        find.replace_all(&text, |found: &regex::Captures<'_>| {
            let own = self.of.get(&found[0].to_lowercase());
            own.map_or("[masked]", String::as_str).to_string()
        })
        .into_owned()
    }
}

impl std::fmt::Debug for Hidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Hidden").field(&self.0.is_some()).finish()
    }
}

/// Two graphs are the same when they say the same.
impl PartialEq for Hidden {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Hidden {}

/// Tells texts apart without keeping them.
pub(super) fn number(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

impl ColumnGraph {
    /// Takes the values that `by` hides out of every piece of code the graph
    /// quotes, now and in later answers. Call it before anything is shown,
    /// written or sent. `false` when it was stopped: such a graph still holds
    /// values.
    #[must_use]
    pub fn hide_values(&mut self, by: Arc<dyn HideValues>, cancelled: &dyn Fn() -> bool) -> bool {
        let mut covered = Vec::with_capacity(self.nodes.len());
        for (i, n) in self.nodes.iter().enumerate() {
            if i % 1024 == 0 && cancelled() {
                return false;
            }
            let d = &self.datasets[n.dataset as usize];
            covered.push(n.kind == NodeKind::Column && by.covers(&d.schema, &d.name, &n.name));
        }
        let is = |n: NodeId| covered[n as usize];
        let mut places: HashSet<(ProcessId, u32)> = self
            .uses
            .iter()
            .filter(|u| is(u.node))
            .map(|u| (u.process, u.line))
            .collect();
        for e in &self.edges {
            if is(e.from) || is(e.to) {
                places.insert((e.process, e.line));
            }
        }
        for u in &self.unknowns {
            if u.candidates.iter().any(|n| is(*n)) {
                places.insert((u.process, u.line));
            }
        }
        let mut parts = HashMap::with_capacity(self.texts.sources.len());
        for (i, s) in self.texts.sources.iter().enumerate() {
            if cancelled() {
                return false;
            }
            parts.insert(i as SourceId, Parts::of(s, by.as_ref()));
        }
        // What was resolved counts for all of the code around it: an alias or
        // a star does not spell the column out.
        for (process, line) in &places {
            if let Some(source) = self.texts.source_of(*process) {
                let at = self.texts.sources[source as usize].line(*line).start;
                if let Some(p) = parts.get_mut(&source) {
                    let i = p.index(at);
                    p.list[i].covered = true;
                }
            }
        }
        for (source, p) in &mut parts {
            if p.kind != Kind::Prose && p.list.iter().any(|p| p.covered) {
                let s = &self.texts.sources[*source as usize];
                p.remarks = remarks_in(&s.path, &s.text)
                    .into_iter()
                    .filter(|r| {
                        s.text[r.start as usize..r.end as usize]
                            .trim_end()
                            .contains('\n')
                    })
                    .collect();
            }
        }

        let columns = self
            .nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Column | NodeKind::Measure))
            .map(|n| n.name.as_str());
        let tables = self
            .datasets
            .iter()
            .filter(|d| d.kind != DatasetKind::File)
            .flat_map(|d| [d.schema.as_str(), d.name.as_str()]);
        let items = self.items.iter().map(|i| i.name.as_str());
        let names = columns
            .chain(tables)
            .chain(items)
            .filter(|name| !name.is_empty())
            .map(str::to_lowercase)
            .collect();
        let mut rules = Rules {
            by,
            names,
            places,
            parts,
            texts_missing: self.texts.missing,
            raw: self.unknowns.iter().map(|u| number(&u.subject)).collect(),
            stand_ins: StandIns::default(),
        };
        let private: Vec<&str> = self
            .pivots
            .iter()
            .filter(|p| {
                p.of.iter().any(|n| is(*n))
                    || rules.by.covers("", "", &p.by)
                    || (p.unsure && rules.covers(self, p.process, p.line))
            })
            .flat_map(|p| p.names.iter().map(String::as_str))
            .collect();
        rules.stand_ins = StandIns::new(private);

        let none = BTreeSet::new();
        let mut said = Vec::with_capacity(self.edges.len());
        for (i, e) in self.edges.iter().enumerate() {
            if i % 1024 == 0 && cancelled() {
                return false;
            }
            said.push(if e.expression.is_empty() {
                String::new()
            } else {
                // An event describes a link in words.
                let words = self.processes[e.process as usize].kind == ProcessKind::Run;
                rules.excerpt(
                    &e.expression,
                    rules.covers(self, e.process, e.line),
                    words,
                    &none,
                )
            });
        }
        let mut open = Vec::with_capacity(self.unknowns.len());
        for (i, u) in self.unknowns.iter().enumerate() {
            if i % 1024 == 0 && cancelled() {
                return false;
            }
            let here = rules.covers(self, u.process, u.line);
            open.push(rules.excerpt(&u.subject, here, false, &u.mentions));
        }
        for (e, text) in self.edges.iter_mut().zip(said) {
            e.expression = text;
        }
        for (u, text) in self.unknowns.iter_mut().zip(open) {
            u.subject = text;
        }
        // Addresses can carry a password or a signature.
        let outside = |place: &mut Place| {
            if let Place::External(text) = place {
                *text = rules.by.secrets(text);
            }
        };
        for d in &mut self.datasets {
            outside(&mut d.place);
            if d.kind == DatasetKind::File {
                d.name = rules.by.secrets(&d.name);
            }
        }
        for w in &mut self.wild {
            if let Some(place) = &mut w.place {
                outside(place);
            }
        }
        // The service's own words.
        for n in &mut self.not_read {
            n.reason = rules.by.secrets(&n.reason);
        }
        for (_, reason) in &mut self.unlisted {
            *reason = rules.by.secrets(reason);
        }
        self.hidden = Hidden(Some(Arc::new(rules)));
        true
    }

    /// Why the masking rules could not be read, if so.
    pub fn rules_unread(&self) -> Option<&str> {
        self.hidden.0.as_ref()?.by.unreadable()
    }

    /// Why every column counts as masked, for whoever reads the answer.
    pub fn masking_note(&self) -> Option<String> {
        let why = self.rules_unread()?;
        Some(format!(
            "All values in quoted code are hidden, because the masking rules could not be read: {why}"
        ))
    }

    /// A column name as it may be shown: a value that a pivot made a name has
    /// a stand-in.
    pub fn shown<'n>(&self, name: &'n str) -> Cow<'n, str> {
        match &self.hidden.0 {
            Some(rules) => rules.stand_ins.name(name),
            None => Cow::Borrowed(name),
        }
    }

    /// A label as it may be shown, with stand-ins for the names in it.
    pub(super) fn shown_label(&self, label: String) -> String {
        match &self.hidden.0 {
            Some(rules) => rules.stand_ins.in_text(label),
            None => label,
        }
    }

    /// The name behind a stand-in, to look things up. Never shown.
    pub fn unshown<'n>(&'n self, name: &'n str) -> &'n str {
        let Some(rules) = &self.hidden.0 else {
            return name;
        };
        let mut all = rules.stand_ins.of.iter();
        let real = all.find(|(_, own)| own.eq_ignore_ascii_case(name));
        real.map_or(name, |(real, _)| real.as_str())
    }

    /// Tells unknowns apart that only differ in what is hidden.
    pub(super) fn unknown_number(&self, i: usize) -> u64 {
        match &self.hidden.0 {
            Some(rules) => rules.raw[i],
            None => number(&self.unknowns[i].subject),
        }
    }

    /// A line of the code of `process` as it may be shown.
    pub fn line_to_show(&self, process: ProcessId, line: u32, text: &str) -> String {
        let Some(rules) = &self.hidden.0 else {
            return text.to_string();
        };
        let loose = self.texts.source_of(process).is_some_and(|source| {
            let at = self.texts.sources[source as usize].line(line);
            rules.parts[&source].is_loose(&at, text)
        });
        let covered = rules.covers(self, process, line);
        rules.excerpt(text, covered, loose, &BTreeSet::new())
    }

    /// A piece `at` of a source that names `column` of `table`, as it may be
    /// shown. It starts in the middle of a line when `cut`.
    pub(super) fn mention_to_show(
        &self,
        (table, column): (DatasetId, &str),
        (source, at): (SourceId, Range<u32>),
        cut: bool,
        comment: bool,
    ) -> String {
        let s = &self.texts.sources[source as usize];
        let text = &s.text[at.start as usize..at.end as usize];
        let Some(rules) = &self.hidden.0 else {
            return text.to_string();
        };
        let d = &self.datasets[table as usize];
        let parts = &rules.parts[&source];
        let covered = parts.part(at.start).covered || rules.by.covers(&d.schema, &d.name, column);
        // Inside a line nobody knows whether a quote opens or closes.
        let loose = comment || cut || parts.is_loose(&at, text);
        rules.excerpt(text, covered, loose, &BTreeSet::new())
    }
}

#[cfg(test)]
mod tests {
    use super::super::build::{Input, build};
    use super::super::export;
    use super::super::graph::Limits;
    use super::super::impact::{Impact, Target, impact, sources, tables, target};
    use super::super::testkit::{Lab, links};
    use super::*;

    /// Everything about `ssn` is private and `hunter2` is a secret.
    struct Ssn;

    impl HideValues for Ssn {
        fn covers(&self, _: &str, _: &str, column: &str) -> bool {
            column.eq_ignore_ascii_case("ssn")
        }

        fn touches(&self, text: &str) -> bool {
            text.to_lowercase().contains("ssn")
        }

        fn excerpt(&self, e: &Excerpt<'_>) -> String {
            if !e.text.is_empty() && (e.covered || self.touches(e.text) || e.words.contains("ssn"))
            {
                "[masked]".into()
            } else {
                self.secrets(e.text)
            }
        }

        fn secrets(&self, text: &str) -> String {
            text.replace("hunter2", "<redacted>")
        }
    }

    fn hide(mut g: ColumnGraph) -> ColumnGraph {
        assert!(g.hide_values(Arc::new(Ssn), &|| false));
        g
    }

    fn lab() -> Lab {
        Lab::new()
            .lakehouse("Gold")
            .warehouse("Wh")
            .table("Gold.dbo.people", "id ssn region")
    }

    fn graph() -> ColumnGraph {
        lab()
            .module(
                "Wh",
                "v",
                Some(
                    "CREATE VIEW dbo.v AS SELECT id, CASE WHEN ssn = 'ann smith' THEN 1 END AS flag FROM Gold.dbo.people",
                ),
            )
            .module(
                "Wh",
                "v2",
                Some(
                    "CREATE VIEW dbo.v2 AS SELECT CASE WHEN region = 'x' THEN 'hunter2' END AS w, CONCAT(region, ' west') AS r FROM Gold.dbo.people",
                ),
            )
            .module(
                "Wh",
                "p",
                Some(
                    "CREATE PROCEDURE dbo.p AS\nBEGIN\nDECLARE @q nvarchar(max) = 'SELECT ssn FROM Gold.dbo.people WHERE ssn = ''ann smith''';\nEXEC(@q);\nEND",
                ),
            )
            .notebook(
                "Nb",
                "Gold",
                &[
                    "# ssn of ann smith was wrong\nprint(1)",
                    "helper(ssn='ann smith')",
                    "df = spark.read.parquet('https://hunter2@x.net/a')\ndf.select('id').write.saveAsTable('t2')",
                ],
            )
            .build()
    }

    /// Whatever is written out of the graph, in every format.
    fn everything(g: &ColumnGraph) -> String {
        let mut out = vec![
            export::graph_json(g).to_string(),
            export::graph_csv(g),
            export::graph_markdown(g),
            export::graph_mermaid(g),
            export::openlineage_ndjson(g, "2026-01-01T00:00:00Z"),
        ];
        // An answer repeats the name it was asked about, so ask for this one
        // only where a pivot made it a column.
        let mut columns = vec!["ssn", "id", "region", "flag"];
        if (g.nodes.iter()).any(|n| n.name.eq_ignore_ascii_case("Ann Smith")) {
            columns.push("Ann Smith");
        }
        for (dataset, _) in tables(g) {
            for column in &columns {
                let t = Target {
                    dataset,
                    column: (*column).into(),
                };
                let (i, s) = (impact(g, &t), sources(g, &t));
                out.extend([
                    export::impact_json(&i).to_string(),
                    export::impact_csv(&i),
                    export::impact_markdown(&i),
                    export::sources_json(&s).to_string(),
                    export::sources_csv(&s),
                    export::sources_markdown(&s),
                ]);
            }
        }
        out.join("\n").to_lowercase()
    }

    fn about(g: &ColumnGraph, table: &str, column: &str) -> Impact {
        impact(g, &target(g, table, column).expect("found"))
    }

    /// Nothing written about `g` holds `value`, though the code does.
    fn assert_hidden(g: ColumnGraph, value: &str) -> ColumnGraph {
        assert!(everything(&g).contains(value), "{value} is not quoted");
        let g = hide(g);
        let after = everything(&g);
        if let Some(at) = after.find(value) {
            let near: String = after[..at].chars().rev().take(200).collect();
            let near: String = near.chars().rev().collect();
            panic!("{value} is left after {near}");
        }
        g
    }

    #[test]
    fn no_answer_or_export_holds_a_value_of_a_masked_column() {
        let g = assert_hidden(graph(), "ann smith");
        assert_hidden(graph(), "hunter2");
        let after = everything(&g);
        assert!(after.contains("[masked]"));
        assert!(after.contains("west"), "other values stay");
    }

    #[test]
    fn hiding_values_changes_no_link() {
        let (plain, g) = (graph(), hide(graph()));
        assert_eq!(links(&plain).len(), links(&g).len());
        let count = |i: &Impact| {
            (
                i.hits.len(),
                i.open.len(),
                i.elsewhere.len(),
                i.possible.len(),
            )
        };
        for (dataset, _) in tables(&plain) {
            let t = Target {
                dataset,
                column: "ssn".into(),
            };
            assert_eq!(count(&impact(&plain, &t)), count(&impact(&g, &t)));
        }
    }

    #[test]
    fn a_line_is_judged_by_the_code_around_it() {
        let case = "SELECT CASE p.ssn\n    WHEN '123-45-6789' THEN p.region\n  END AS r FROM Gold.dbo.people p";
        let list = "SELECT p.region FROM Gold.dbo.people p\nWHERE p.ssn IN ('987-65-4321',\n '123-45-6789') AND p.region > ''";
        for code in [case, list] {
            // A view read from its catalog, and dynamic SQL, where only the
            // search for names finds the line.
            let g = lab()
                .module("Wh", "v", Some(&format!("CREATE VIEW dbo.v AS {code}")))
                .build();
            let line = 1 + code
                .lines()
                .position(|l| l.contains("123-45"))
                .expect("a line") as u32;
            let g = hide(g);
            let shown = g.line_to_show(
                0,
                line,
                code.lines().nth(line as usize - 1).expect("a line"),
            );
            assert!(!shown.contains("123-45"), "{shown}");
            assert!(!everything(&g).contains("123-45"));

            // A script next to the item folders.
            let tenant = lab();
            let loose = [("scripts/a.sql".to_string(), code.to_string())];
            let g = build(
                &Input {
                    items: &tenant.items,
                    workspaces: &tenant.workspaces,
                    tables: &tenant.tables,
                    loose: &loose,
                    ..Input::default()
                },
                Limits::default(),
                &|| false,
                &mut |_, _| {},
            )
            .expect("built");
            assert!(!about(&g, "people", "region").open.is_empty());
            assert!(!everything(&hide(g)).contains("123-45"));
        }
    }

    #[test]
    fn batches_and_cells_are_judged_on_their_own() {
        let source = |path: &str, text: &str| {
            let mut texts = super::super::mentions::Texts::default();
            let key = super::super::testkit::key("Gold");
            texts.add(key, path, text.into());
            texts.sources.remove(0)
        };
        let covered = |path: &str, text: &str| -> Vec<bool> {
            let parts = Parts::of(&source(path, text), &Ssn);
            parts.list.iter().map(|p| p.covered).collect()
        };
        assert_eq!(
            covered("a.sql", "SELECT 1\nGO\nSELECT ssn\ngo 2\nSELECT 2\n"),
            [false, true, false]
        );
        assert_eq!(
            covered(
                "a.py",
                "# x\n# CELL ********************\nssn\n# CELL ********************\ny\n"
            ),
            [false, true, false]
        );
        assert_eq!(covered("a.tmdl", "a\nGO\nssn\n"), [true]);

        // After a line that leaves a string open, any line can be inside one.
        let text = "a = 'x'\nb = \"\"\"\nann (smith) '\n";
        let parts = Parts::of(&source("a.py", text), &Ssn);
        let s = source("a.py", text);
        let loose = |line| parts.is_loose(&s.line(line), "x");
        assert_eq!([1, 2, 3].map(loose), [false, false, true]);
    }

    #[test]
    fn files_that_are_not_code_and_descriptions_are_hidden_whole() {
        for (path, text) in [
            ("a.yaml", "ssn: DE89 3704\nregion: DE89 3704\n"),
            ("a.ini", "[ssn]\nregion=DE89 3704\n"),
            ("a.xml", "<ssn>1</ssn><region>DE89 3704</region>"),
            ("a.md", "The ssn of region DE89 3704"),
            (
                "a.py",
                "def f():\n    \"\"\"ssn\n    region DE89 3704\n    \"\"\"\n",
            ),
            ("a.sql", "/* ssn\nregion DE89 3704\n*/ SELECT 1"),
        ] {
            let tenant = lab();
            let loose = [(path.to_string(), text.to_string())];
            let g = build(
                &Input {
                    items: &tenant.items,
                    workspaces: &tenant.workspaces,
                    tables: &tenant.tables,
                    loose: &loose,
                    ..Input::default()
                },
                Limits::default(),
                &|| false,
                &mut |_, _| {},
            )
            .expect("built");
            assert_hidden(g, "de89 3704");
        }
        let event = r#"{"eventTime":"2026-01-01T00:00:00Z","job":{"namespace":"n","name":"j"},"run":{"runId":"1"},"outputs":[{"namespace":"n","name":"out","facets":{"columnLineage":{"fields":{"b":{"inputFields":[{"namespace":"n","name":"people","field":"ssn","transformations":[{"type":"DIRECT","subtype":"TRANSFORMATION","description":"was ann smith"}]}]}}}}}]}"#;
        assert_hidden(lab().event(event).build(), "ann smith");
    }

    #[test]
    fn values_that_a_pivot_made_names_get_stand_ins() {
        let view = |by: &str| {
            lab()
                .module(
                    "Wh",
                    "wide",
                    Some(&format!(
                        "CREATE VIEW dbo.wide AS SELECT [Ann Smith], [Ann] FROM (SELECT region, {by} FROM Gold.dbo.people) s \
                         PIVOT (COUNT(region) FOR {by} IN ([Ann Smith], [Ann])) p"
                    )),
                )
                .module(
                    "Wh",
                    "next",
                    Some("CREATE VIEW dbo.next AS SELECT [Ann Smith] AS x FROM dbo.wide"),
                )
                .build()
        };
        let plain = view("ssn");
        let count = links(&plain).len();
        assert!(count > 2);
        let g = assert_hidden(plain, "ann smith");
        assert_eq!(links(&g).len(), count);
        // Asked by its name or by its stand-in, it is the same column.
        let (real, own) = (
            about(&g, "wide", "Ann Smith"),
            about(&g, "wide", "[masked 1]"),
        );
        assert_eq!(real, own);
        assert_eq!(real.column, "[masked 1]");
        assert!(!real.hits.is_empty());
        assert_eq!(g.shown("ANN"), "[masked 2]");
        assert_eq!(g.shown("Anna"), "Anna");

        // Another column's values are not private.
        let other = hide(view("id"));
        assert_eq!(other.shown("Ann Smith"), "Ann Smith");
    }

    #[test]
    fn stand_ins_replace_whole_names_only() {
        let s = StandIns::new(vec!["Ann Smith", "ann", "ANN", "x.y", "\u{d6}zg\u{fc}r"]);
        for (text, wanted) in [
            (
                "SELECT [Ann Smith], Ann, Anna",
                "SELECT [[masked 1]], [masked 2], Anna",
            ),
            ("Ann Smithson", "[masked 2] Smithson"),
            ("x.y xzy", "[masked 3] xzy"),
            ("\u{f6}ZG\u{dc}R_", "\u{f6}ZG\u{dc}R_"),
            ("\u{f6}ZG\u{dc}R", "[masked 4]"),
        ] {
            assert_eq!(s.in_text(text.into()), wanted);
        }
    }

    #[test]
    fn places_that_only_differ_in_a_hidden_value_stay_apart() {
        let g = lab()
            .module(
                "Wh",
                "p",
                Some(
                    "CREATE PROCEDURE dbo.p @t sysname AS EXEC('SELECT ssn, 1 AS a FROM ' + @t); EXEC('SELECT ssn, 2 AS a FROM ' + @t);",
                ),
            )
            .build();
        let rows = |g: &ColumnGraph| about(g, "people", "ssn").open.len();
        let before = rows(&g);
        assert!(before > 1, "{before}");
        assert_eq!(rows(&hide(g)), before);
    }

    #[test]
    fn a_long_line_is_read_only_around_the_name() {
        let far = "x".repeat(50_000);
        let text = format!("SELECT '{far}', ssn, region, '{far}'");
        let tenant = lab();
        let loose = [("a.sql".to_string(), text)];
        let g = build(
            &Input {
                items: &tenant.items,
                workspaces: &tenant.workspaces,
                tables: &tenant.tables,
                loose: &loose,
                ..Input::default()
            },
            Limits::default(),
            &|| false,
            &mut |_, _| {},
        )
        .expect("built");
        let quoted = |g: &ColumnGraph| about(g, "people", "region").open[0].subject.clone();
        assert!(quoted(&g).len() < 200 && quoted(&g).contains("ssn, region"));
        assert_eq!(quoted(&hide(g)), "[masked]");
    }

    #[test]
    fn a_stopped_run_says_so() {
        assert!(!graph().hide_values(Arc::new(Ssn), &|| true));
    }
}
