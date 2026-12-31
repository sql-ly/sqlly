//! Name lookup inside one `SELECT`: which source owns `a.b` or a bare `b`.
//!
//! The rule everywhere: one possible owner is an answer, two are a gap. A
//! bare name is only given to a source with an unknown column list when no
//! other source, in this query or one around it, could hold it.

use super::graph::{Builder, NodeId, ProcessId, Site, UnknownReason, Usage};
use super::relation::{Field, Found, Gap, Relation, either};

#[derive(Clone, Debug)]
pub struct Source {
    /// The alias, or the last part of the name, lowercase.
    pub alias: Option<String>,
    /// Lowercase name parts of an unaliased table, for `dbo.orders.id`.
    pub path: Vec<String>,
    pub rel: Relation,
    /// The right side of a semi or anti join: usable in its `ON`, gone after.
    pub hidden: bool,
}

#[derive(Default)]
pub struct Scope<'p> {
    pub sources: Vec<Source>,
    pub parent: Option<&'p Scope<'p>>,
    /// Lowercase names merged by `USING`, in the order `*` gives them.
    pub merged: Vec<String>,
    /// Select-list names usable in `GROUP BY`, `HAVING` and `ORDER BY`.
    pub aliases: Vec<Field>,
}

enum Holds {
    Listed,
    Maybe,
    No,
}

fn holds(rel: &Relation, lower: &str) -> Holds {
    if rel.fields.iter().any(|f| f.name.to_lowercase() == *lower) {
        Holds::Listed
    } else if rel.opaque.is_some()
        || rel.quiet
        || rel.open.iter().any(|o| !o.except.contains(lower))
    {
        Holds::Maybe
    } else {
        Holds::No
    }
}

pub enum Lookup {
    One(Field),
    Ambiguous(Vec<NodeId>),
    Opaque(Gap),
    Missing,
    Quiet,
}

impl Scope<'_> {
    pub fn by_alias(&self, alias: &str) -> Option<&Source> {
        let lower = alias.to_lowercase();
        self.sources
            .iter()
            .filter(|s| !s.hidden)
            .find(|s| s.alias.as_deref() == Some(lower.as_str()))
            .or_else(|| self.parent.and_then(|p| p.by_alias(alias)))
    }

    /// `dbo.orders` in `dbo.orders.id`: an unaliased source named that way.
    pub fn by_path(&self, parts: &[String]) -> Option<&Source> {
        let wanted: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        let mut hits = self
            .sources
            .iter()
            .filter(|s| !s.hidden && !s.path.is_empty() && s.path.ends_with(&wanted));
        match (hits.next(), hits.next()) {
            (Some(one), None) => Some(one),
            (None, _) => self.parent.and_then(|p| p.by_path(parts)),
            _ => None,
        }
    }

    /// A bare column name.
    pub fn bare(&self, b: &mut Builder, name: &str, use_: UseSite) -> Lookup {
        let lower = name.to_lowercase();
        let visible = || self.sources.iter().filter(|s| !s.hidden);
        let listed: Vec<&Source> = visible()
            .filter(|s| matches!(holds(&s.rel, &lower), Holds::Listed))
            .collect();
        let maybe: Vec<&Source> = visible()
            .filter(|s| matches!(holds(&s.rel, &lower), Holds::Maybe))
            .collect();
        if self.merged.contains(&lower) && listed.len() + maybe.len() > 1 {
            let mut f = Field::named(name);
            for s in listed.iter().chain(&maybe) {
                match find_in(b, &s.rel, name, use_) {
                    Lookup::One(one) => f.absorb(&one, Usage::Identity),
                    Lookup::Opaque(gap) => {
                        f.gaps.insert(gap);
                    }
                    _ => {}
                }
            }
            return Lookup::One(f);
        }
        // A select-list name beats a source that only might hold it.
        if listed.is_empty()
            && let Some(f) = self.aliases.iter().find(|f| f.name.to_lowercase() == lower)
        {
            if use_.record {
                b.saw(use_.process, name, use_.line, use_.site);
            }
            return Lookup::One(f.clone());
        }
        match (listed.as_slice(), maybe.as_slice()) {
            ([one], _) => return find_in(b, &one.rel, name, use_),
            ([], []) => {}
            ([], [one]) => {
                // Valid code cannot name a column of an outer query that an
                // inner source also has, but the inner list is unknown here,
                // so an outer owner leaves two answers.
                let outer = self.parent.map(|p| {
                    p.bare(
                        b,
                        name,
                        UseSite {
                            record: false,
                            ..use_
                        },
                    )
                });
                return match outer {
                    None | Some(Lookup::Missing | Lookup::Quiet) => {
                        find_in(b, &one.rel, name, use_)
                    }
                    Some(other) => {
                        let mut candidates = candidates_of(other);
                        candidates.extend(candidates_of(find_in(
                            b,
                            &one.rel,
                            name,
                            UseSite {
                                record: false,
                                ..use_
                            },
                        )));
                        Lookup::Ambiguous(candidates)
                    }
                };
            }
            (many, more) => {
                let mut candidates = Vec::new();
                let mut unread: Option<Gap> = None;
                for s in many.iter().chain(more) {
                    let site = UseSite {
                        record: false,
                        ..use_
                    };
                    match find_in(b, &s.rel, name, site) {
                        Lookup::Opaque(gap) => unread = either(unread, Some(gap)),
                        found => candidates.extend(candidates_of(found)),
                    }
                }
                return match unread {
                    Some(mut gap) => {
                        gap.candidates.extend(candidates);
                        gap.candidates.sort_unstable();
                        gap.candidates.dedup();
                        Lookup::Opaque(gap)
                    }
                    None => Lookup::Ambiguous(candidates),
                };
            }
        }
        match self.parent {
            Some(p) => p.bare(b, name, use_),
            None => Lookup::Missing,
        }
    }
}

fn candidates_of(l: Lookup) -> Vec<NodeId> {
    match l {
        Lookup::One(f) => f.origins.into_keys().collect(),
        Lookup::Ambiguous(c) => c,
        Lookup::Opaque(g) => g.candidates,
        Lookup::Missing | Lookup::Quiet => Vec::new(),
    }
}

/// Where a name is used, so the read can be recorded against the code.
#[derive(Clone, Copy, Debug)]
pub struct UseSite {
    pub process: ProcessId,
    pub line: u32,
    pub site: Site,
    pub record: bool,
}

/// Looks a name up in one source and records the read of a stored column.
pub fn find_in(b: &mut Builder, rel: &Relation, name: &str, use_: UseSite) -> Lookup {
    b.work(rel.fields.len());
    let found = rel.find(b, name);
    if use_.record && matches!(found, Found::One(_) | Found::Quiet) {
        b.saw(use_.process, name, use_.line, use_.site);
    }
    match found {
        Found::One(f) => {
            // Naming a column of a derived table or a temp table names the
            // stored column behind it: without that one, this fails.
            if use_.record {
                for node in f.origins.keys() {
                    b.column_use(*node, use_.process, use_.line, false);
                }
            }
            Lookup::One(f)
        }
        Found::Missing => Lookup::Missing,
        Found::Ambiguous(c) => Lookup::Ambiguous(c),
        Found::Opaque(g) => Lookup::Opaque(g),
        Found::Quiet => Lookup::Quiet,
    }
}

/// Turns a lookup into a field, with the failure kept as a gap.
pub fn resolved(lookup: Lookup, name: &str, line: u32) -> Field {
    match lookup {
        Lookup::One(mut f) => {
            f.name = name.to_string();
            f
        }
        Lookup::Quiet => Field::named(name),
        Lookup::Opaque(mut gap) => {
            gap.line = line;
            let mut f = Field::named(name);
            f.gaps.insert(gap);
            f
        }
        Lookup::Ambiguous(candidates) => {
            let mut gap = Gap::new(UnknownReason::Ambiguous, name, line);
            gap.candidates = candidates;
            let mut f = Field::named(name);
            f.gaps.insert(gap);
            f
        }
        Lookup::Missing => {
            let mut f = Field::named(name);
            f.gaps
                .insert(Gap::new(UnknownReason::ColumnNotFound, name, line));
            f
        }
    }
}

/// Everything the visible sources hold, as `SELECT *` gives it. Stored
/// columns are recorded as read through a star.
pub fn star(b: &mut Builder, sources: &[&Relation], use_: UseSite) -> Relation {
    let mut out = Relation::default();
    for rel in sources {
        b.work(rel.fields.len());
        if let Some(base) = rel.base {
            if rel.open.is_empty() {
                for node in rel.nodes().collect::<Vec<_>>() {
                    b.column_use(node, use_.process, use_.line, true);
                }
            } else {
                let rows = b.rows(base);
                b.column_use(rows, use_.process, use_.line, true);
            }
        }
        let mut copy = (*rel).clone();
        copy.rows.clear();
        copy.row_gaps.clear();
        out = out.beside(copy);
    }
    out
}

/// Every column of `rel` counts for one result, as in `CHECKSUM(*)` or
/// `distinct()`: without one of them it still runs and says something else.
/// Gives the value made of all of them.
pub fn whole(b: &mut Builder, rel: &Relation, use_: UseSite) -> Field {
    b.work(rel.fields.len());
    let mut out = Field::default();
    for f in &rel.fields {
        out.absorb(f, Usage::Transformation);
        for node in f.origins.keys() {
            b.column_use(*node, use_.process, use_.line, true);
        }
    }
    for open in &rel.open {
        for d in &open.datasets {
            let rows = b.rows(*d);
            b.whole_use(rows, use_.process, use_.line, &open.except);
        }
    }
    if !rel.open.is_empty() {
        let mut gap = Gap::new(UnknownReason::ColumnsNotKnown, "*", use_.line);
        gap.tables = rel.open_tables().collect();
        out.gaps.insert(gap);
    }
    out.gaps.extend(rel.opaque.iter().cloned());
    out
}
