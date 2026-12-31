//! What a table expression produces: a set of named fields and where each
//! came from. SQL queries, Spark DataFrames and Power Query steps all reduce
//! to one of these, so every reader answers "which source column is this?"
//! by the same rules.

use std::collections::{BTreeMap, BTreeSet};

use super::graph::{
    Builder, DatasetId, Edge, Evidence, NodeId, ProcessId, StarPass, Unknown, UnknownReason, Usage,
    mentions,
};

/// Source columns with the strongest use made of each.
pub type Origins = BTreeMap<NodeId, Usage>;

pub fn add_origin(into: &mut Origins, node: NodeId, usage: Usage) {
    into.entry(node)
        .and_modify(|u| *u = (*u).min_role(usage))
        .or_insert(usage);
}

impl Usage {
    /// Of two roles one column plays in one output, the one worth keeping: a
    /// value link outranks an influence, and an aggregation outranks a copy.
    fn min_role(self, other: Usage) -> Usage {
        match (self.is_direct(), other.is_direct()) {
            (true, true) => self.max(other),
            (true, false) => self,
            (false, true) => other,
            (false, false) => self.min(other),
        }
    }
}

/// Something a field depends on that could not be resolved.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Gap {
    pub reason: UnknownReason,
    pub subject: String,
    pub candidates: Vec<NodeId>,
    /// Tables whose columns are involved without being known.
    pub tables: Vec<DatasetId>,
    pub line: u32,
}

impl Gap {
    pub fn new(reason: UnknownReason, subject: impl Into<String>, line: u32) -> Self {
        Self {
            reason,
            subject: subject.into(),
            candidates: Vec::new(),
            tables: Vec::new(),
            line,
        }
    }

    /// Anything `rel` holds, or may hold, can be what was meant.
    pub fn over(&mut self, rel: &Relation) {
        self.candidates.extend(rel.nodes());
        self.tables.extend(rel.open_tables());
        if let Some(o) = &rel.opaque {
            self.candidates.extend(&o.candidates);
            self.tables.extend(&o.tables);
        }
        self.candidates.sort_unstable();
        self.candidates.dedup();
        self.tables.sort_unstable();
        self.tables.dedup();
    }
}

/// One gap for what either side does not know, holding what both may be.
pub fn either(a: Option<Gap>, b: Option<Gap>) -> Option<Gap> {
    let (mut a, b) = match (a, b) {
        (Some(a), Some(b)) => (a, b),
        (a, b) => return a.or(b),
    };
    a.candidates.extend(b.candidates);
    a.tables.extend(b.tables);
    a.candidates.sort_unstable();
    a.candidates.dedup();
    a.tables.sort_unstable();
    a.tables.dedup();
    Some(a)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub origins: Origins,
    pub gaps: BTreeSet<Gap>,
    /// The code that computes it, shortened; empty for a plain copy.
    pub text: String,
}

impl Field {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Adds what `other` depends on, used here as `usage`.
    pub fn absorb(&mut self, other: &Field, usage: Usage) {
        for (node, inner) in &other.origins {
            add_origin(&mut self.origins, *node, usage.after(*inner));
        }
        self.gaps.extend(other.gaps.iter().cloned());
        if self.text.is_empty() {
            self.text.clone_from(&other.text);
        }
    }
}

/// A source whose full column list is not known: any name that is not listed
/// among the fields may still be one of its columns. More than one dataset
/// means a union by name: the column comes from each of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    pub datasets: Vec<DatasetId>,
    /// Lowercase names that no longer pass through.
    pub except: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relation {
    pub fields: Vec<Field>,
    pub open: Vec<Open>,
    /// Holds further columns nothing here can name.
    pub opaque: Option<Gap>,
    /// Columns that decide which rows exist.
    pub rows: Origins,
    pub row_gaps: BTreeSet<Gap>,
    /// Set when this is a stored table or view read directly.
    pub base: Option<DatasetId>,
    /// System views: names in them are neither lineage nor a gap.
    pub quiet: bool,
}

pub enum Found {
    One(Field),
    /// No source has it and every source's columns are known.
    Missing,
    /// It could be any of these.
    Ambiguous(Vec<NodeId>),
    /// Hidden behind something that could not be read.
    Opaque(Gap),
    Quiet,
}

impl Relation {
    /// A stored table or view as a source.
    pub fn table(b: &Builder, dataset: DatasetId) -> Self {
        let mut r = Relation {
            base: Some(dataset),
            ..Relation::default()
        };
        match &b.graph.datasets[dataset as usize].known {
            Some(columns) => {
                for id in columns {
                    let mut f = Field::named(b.graph.nodes[*id as usize].name.clone());
                    f.origins.insert(*id, Usage::Identity);
                    r.fields.push(f);
                }
            }
            None => r.open.push(Open {
                datasets: vec![dataset],
                except: BTreeSet::new(),
            }),
        }
        r
    }

    pub fn opaque(reason: UnknownReason, subject: impl Into<String>, line: u32) -> Self {
        Relation {
            opaque: Some(Gap::new(reason, subject, line)),
            ..Relation::default()
        }
    }

    pub fn quiet() -> Self {
        Relation {
            quiet: true,
            ..Relation::default()
        }
    }

    /// Every column is listed in `fields`, in order.
    pub fn closed(&self) -> bool {
        self.open.is_empty() && self.opaque.is_none() && !self.quiet
    }

    /// Finds a column by name. Creates the node when an open source must own
    /// it.
    pub fn find(&self, b: &mut Builder, name: &str) -> Found {
        let wanted = name.to_lowercase();
        let mut hits = self
            .fields
            .iter()
            .filter(|f| f.name.to_lowercase() == wanted);
        if let Some(first) = hits.next() {
            let rest: Vec<&Field> = hits.collect();
            if rest.iter().all(|f| f.origins == first.origins) {
                return Found::One(first.clone());
            }
            return Found::Ambiguous(
                std::iter::once(first)
                    .chain(rest)
                    .flat_map(|f| f.origins.keys().copied())
                    .collect(),
            );
        }
        let open: Vec<&Open> = self
            .open
            .iter()
            .filter(|o| !o.except.contains(&wanted))
            .collect();
        if let Some(gap) = &self.opaque {
            // It may be in a table beside the part nobody can read.
            let mut gap = gap.clone();
            for dataset in open.iter().flat_map(|o| &o.datasets) {
                gap.candidates.push(b.column(*dataset, name));
            }
            gap.candidates.sort_unstable();
            gap.candidates.dedup();
            return Found::Opaque(gap);
        }
        match open.as_slice() {
            [] if self.quiet => Found::Quiet,
            [] => Found::Missing,
            [one] => {
                let mut f = Field::named(name);
                for dataset in &one.datasets {
                    f.origins.insert(b.column(*dataset, name), Usage::Identity);
                }
                Found::One(f)
            }
            many => Found::Ambiguous(
                many.iter()
                    .flat_map(|o| o.datasets.iter())
                    .map(|d| b.column(*d, name))
                    .collect(),
            ),
        }
    }

    /// Drops a column by name, as `DataFrame.drop` and `RemoveColumns` do.
    pub fn remove(&mut self, name: &str) {
        let lower = name.to_lowercase();
        self.fields.retain(|f| f.name.to_lowercase() != lower);
        for o in &mut self.open {
            o.except.insert(lower.clone());
        }
        self.base = None;
    }

    /// Drops the column a DataFrame's own attribute names, as in
    /// `a.join(b, a.id == b.id).drop(b.id)`: the other `id` stays.
    pub fn remove_bound(&mut self, b: &Builder, name: &str, bound: &Field) {
        let lower = name.to_lowercase();
        let same = |f: &Field| f.name.to_lowercase() == lower;
        let listed = self.fields.iter().filter(|f| same(f)).count();
        let of = |o: &Open| {
            !o.except.contains(&lower)
                && bound
                    .origins
                    .keys()
                    .any(|n| o.datasets.contains(&b.graph.nodes[*n as usize].dataset))
        };
        let open = self
            .open
            .iter()
            .filter(|o| !o.except.contains(&lower))
            .count();
        if listed + open <= 1 {
            self.remove(name);
            return;
        }
        self.base = None;
        self.fields
            .retain(|f| !same(f) || f.origins != bound.origins);
        if self.fields.iter().filter(|f| same(f)).count() == listed {
            for o in &mut self.open {
                if of(o) {
                    o.except.insert(lower.clone());
                }
            }
        }
    }

    /// Adds a column, or replaces the one of that name in place.
    pub fn set(&mut self, field: Field) {
        let lower = field.name.to_lowercase();
        self.base = None;
        for o in &mut self.open {
            o.except.insert(lower.clone());
        }
        match self
            .fields
            .iter_mut()
            .find(|f| f.name.to_lowercase() == lower)
        {
            Some(slot) => *slot = field,
            None => self.fields.push(field),
        }
    }

    /// Both relations side by side, as a join gives them.
    pub fn beside(mut self, other: Relation) -> Relation {
        self.fields.extend(other.fields);
        self.open.extend(other.open);
        self.opaque = either(self.opaque, other.opaque);
        self.quiet |= other.quiet;
        self.absorb_rows_from(&other.rows, &other.row_gaps);
        self.base = None;
        self
    }

    pub fn absorb_rows_from(&mut self, rows: &Origins, gaps: &BTreeSet<Gap>) {
        for (n, u) in rows {
            add_origin(&mut self.rows, *n, *u);
        }
        self.row_gaps.extend(gaps.iter().cloned());
    }

    /// Marks every origin of `field` as deciding which rows exist.
    pub fn influence(&mut self, field: &Field, usage: Usage) {
        for node in field.origins.keys() {
            add_origin(&mut self.rows, *node, usage);
        }
        self.row_gaps.extend(field.gaps.iter().cloned());
    }

    /// `UNION`: columns pair up by position. When either side's columns are
    /// not all known the positions are unknown too, and nothing is paired.
    pub fn union_by_position(mut self, other: Relation, line: u32) -> Relation {
        self.absorb_rows_from(&other.rows, &other.row_gaps);
        self.base = None;
        if self.quiet && other.quiet {
            return self;
        }
        if !self.closed() || !other.closed() || self.fields.len() != other.fields.len() {
            let mut gap = Gap::new(UnknownReason::ColumnsNotKnown, "UNION", line);
            gap.over(&self);
            gap.over(&other);
            let mut r = Relation {
                opaque: Some(gap),
                ..Relation::default()
            };
            r.absorb_rows_from(&self.rows, &self.row_gaps);
            return r;
        }
        for (mine, theirs) in self.fields.iter_mut().zip(&other.fields) {
            mine.absorb(theirs, Usage::Identity);
        }
        self
    }

    /// `unionByName`: columns pair up by name. When both sides must hold the
    /// `same` names, a column listed on one side also comes from the other
    /// side's unlisted table. When they need not, that table may lack it, and
    /// the name is left with more than one possible owner.
    pub fn union_by_name(mut self, b: &mut Builder, mut other: Relation, same: bool) -> Relation {
        self.absorb_rows_from(&other.rows, &other.row_gaps);
        self.base = None;
        self.quiet |= other.quiet;
        let line = self
            .opaque
            .as_ref()
            .or(other.opaque.as_ref())
            .map_or(1, |g| g.line);
        let fill = |b: &mut Builder, rel: &mut Relation, from: &Relation| {
            for theirs in &from.fields {
                let lower = theirs.name.to_lowercase();
                if rel.fields.iter().any(|f| f.name.to_lowercase() == lower) {
                    continue;
                }
                match rel.find(b, &theirs.name) {
                    Found::One(f) if same => rel.fields.push(f),
                    Found::One(f) => {
                        let mut gap = Gap::new(UnknownReason::Ambiguous, &theirs.name, line);
                        gap.candidates = f.origins.into_keys().collect();
                        let mut maybe = Field::named(&theirs.name);
                        maybe.gaps.insert(gap);
                        rel.fields.push(maybe);
                    }
                    _ => {}
                }
            }
        };
        let before = self.clone();
        fill(b, &mut self, &other);
        fill(b, &mut other, &before);
        self.opaque = either(self.opaque, other.opaque);
        for theirs in other.fields {
            let lower = theirs.name.to_lowercase();
            match self
                .fields
                .iter_mut()
                .find(|f| f.name.to_lowercase() == lower)
            {
                Some(mine) => mine.absorb(&theirs, Usage::Identity),
                None => self.fields.push(theirs),
            }
        }
        if same && self.open.len() == 1 && other.open.len() == 1 {
            let theirs = other.open.remove(0);
            let mine = &mut self.open[0];
            mine.except.extend(theirs.except);
            for d in theirs.datasets {
                if !mine.datasets.contains(&d) {
                    mine.datasets.push(d);
                }
            }
        } else {
            self.open.extend(other.open);
        }
        self
    }

    pub fn open_tables(&self) -> impl Iterator<Item = DatasetId> + '_ {
        self.open.iter().flat_map(|o| o.datasets.iter().copied())
    }

    pub fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.fields.iter().flat_map(|f| f.origins.keys().copied())
    }

    /// Renames the columns by position (`AS t(a, b)`, `toDF("a", "b")`).
    pub fn rename_all(mut self, names: &[String], line: u32) -> Relation {
        if names.is_empty() {
            return self;
        }
        self.base = None;
        if !self.closed() || self.fields.len() != names.len() {
            let mut gap = Gap::new(UnknownReason::ColumnsNotKnown, names.join(", "), line);
            gap.over(&self);
            self.fields = names
                .iter()
                .map(|n| Field {
                    name: n.clone(),
                    gaps: BTreeSet::from([gap.clone()]),
                    ..Field::default()
                })
                .collect();
            self.open.clear();
            self.opaque = None;
            self.quiet = false;
            return self;
        }
        for (f, n) in self.fields.iter_mut().zip(names) {
            f.name.clone_from(n);
        }
        self
    }
}

/// Where a write goes and what did it.
#[derive(Clone, Copy, Debug)]
pub struct Write {
    pub target: DatasetId,
    pub process: ProcessId,
    pub evidence: Evidence,
    pub line: u32,
}

impl Builder {
    pub fn gap(&mut self, process: ProcessId, gap: &Gap, extra: &str) -> Option<usize> {
        self.gap_into(process, gap, extra, None)
    }

    /// A gap in what `target` is filled from.
    pub fn gap_into(
        &mut self,
        process: ProcessId,
        gap: &Gap,
        extra: &str,
        target: Option<DatasetId>,
    ) -> Option<usize> {
        let mut words = mentions(&gap.subject);
        words.extend(mentions(extra));
        for node in &gap.candidates {
            words.insert(self.graph.nodes[*node as usize].name.to_lowercase());
        }
        self.unknown(Unknown {
            process,
            line: gap.line,
            reason: gap.reason,
            subject: gap.subject.clone(),
            candidates: gap.candidates.clone(),
            tables: gap.tables.clone(),
            mentions: words,
            target,
        })
    }

    /// Links `field` to one column of the target.
    pub fn write_field(&mut self, w: Write, column: &str, field: &Field) {
        let to = self.column(w.target, column);
        for (from, usage) in &field.origins {
            self.edge(Edge {
                from: *from,
                to,
                usage: *usage,
                evidence: w.evidence,
                process: w.process,
                line: w.line,
                expression: if usage.is_direct() {
                    field.text.clone()
                } else {
                    String::new()
                },
            });
        }
        for gap in &field.gaps {
            self.gap_into(w.process, gap, column, Some(w.target));
        }
    }

    pub fn write_rows(&mut self, w: Write, rel: &Relation) {
        if !rel.rows.is_empty() {
            let to = self.rows(w.target);
            for (from, usage) in &rel.rows {
                self.edge(Edge {
                    from: *from,
                    to,
                    usage: *usage,
                    evidence: w.evidence,
                    process: w.process,
                    line: w.line,
                    expression: String::new(),
                });
            }
        }
        for gap in &rel.row_gaps {
            self.gap_into(w.process, gap, "", Some(w.target));
        }
    }

    /// Writes a whole relation by column name: a view, `CREATE TABLE AS`,
    /// `SELECT INTO` or a DataFrame save.
    pub fn write_by_name(&mut self, w: Write, rel: &Relation) {
        for field in &rel.fields {
            if field.name.is_empty() {
                for gap in &field.gaps {
                    self.gap_into(w.process, gap, "", Some(w.target));
                }
                if !field.origins.is_empty() {
                    let mut gap = Gap::new(UnknownReason::NotFollowed, field.text.clone(), w.line);
                    gap.candidates = field.origins.keys().copied().collect();
                    self.gap_into(w.process, &gap, "", Some(w.target));
                }
                continue;
            }
            let name = field.name.clone();
            self.write_field(w, &name, field);
        }
        // Two sources whose columns are not known: a name could come from
        // either, so no pass is recorded as fact.
        if rel.open.len() > 1 {
            let subject = rel
                .open_tables()
                .map(|d| self.graph.dataset_label(d))
                .collect::<Vec<_>>()
                .join(", ");
            let mut gap = Gap::new(
                UnknownReason::ColumnsNotKnown,
                format!("* ({subject})"),
                w.line,
            );
            gap.tables = rel.open_tables().collect();
            self.gap_into(w.process, &gap, "", Some(w.target));
        } else if let Some(open) = rel.open.first() {
            for from in &open.datasets {
                self.star_pass(StarPass {
                    from: *from,
                    to: w.target,
                    except: open.except.clone(),
                    evidence: w.evidence,
                    process: w.process,
                    line: w.line,
                });
            }
        }
        if let Some(gap) = &rel.opaque {
            self.gap_into(w.process, gap, "", Some(w.target));
        }
        self.write_rows(w, rel);
    }

    /// Writes a relation by position into the named columns, or into the
    /// target's own known list.
    pub fn write_by_position(&mut self, w: Write, columns: Option<Vec<String>>, rel: &Relation) {
        let columns = columns.or_else(|| {
            self.graph.datasets[w.target as usize]
                .known
                .as_ref()
                .map(|ids| {
                    ids.iter()
                        .map(|n| self.graph.nodes[*n as usize].name.clone())
                        .collect()
                })
        });
        if rel.quiet {
            return;
        }
        match columns {
            Some(columns) if rel.closed() && columns.len() == rel.fields.len() => {
                for (column, field) in columns.iter().zip(&rel.fields) {
                    self.write_field(w, column, field);
                }
            }
            _ => {
                let mut gap = rel.opaque.clone().unwrap_or_else(|| {
                    let mut gap = Gap::new(
                        UnknownReason::ColumnsNotKnown,
                        format!("INSERT INTO {}", self.graph.table_name(w.target)),
                        w.line,
                    );
                    gap.tables.push(w.target);
                    gap
                });
                gap.over(rel);
                self.gap_into(w.process, &gap, "", Some(w.target));
            }
        }
        self.write_rows(w, rel);
    }
}
