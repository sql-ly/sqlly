//! What the readers left unexplained: places that name the column asked
//! about, and items that open its table, with nothing to show for it.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use super::graph::{
    ColumnGraph, DatasetId, DatasetKind, GraphItem, Place, ProcessId, UnknownReason, WildPath,
};
use super::impact::{Open, Target};
use super::keys::not_names;
use super::mentions::{Mention, SourceId};
use super::pyspark::{WILD, wild_path};
use super::remarks::remarks_in;
use crate::model::{ItemType, ResourceKey};

/// Mentions of one item shown one by one; more are put together.
const PER_ITEM: usize = 5;
/// Mentions shown one by one in all.
const IN_ALL: usize = 30;
/// Places named in a row that stands for many.
const PLACES: usize = 20;
/// Table names searched for in one question.
const TABLES: usize = 200;
/// A line longer than this is shown around the name.
const LONG_LINE: usize = 300;

struct Net<'g> {
    g: &'g ColumnGraph,
    /// The column asked about.
    asked: &'g Target,
    starts: BTreeMap<SourceId, Vec<(u32, ProcessId)>>,
}

/// `relevant` are the unknowns already in the answer, `rows` the processes
/// that have a row in it.
pub fn unexplained(
    g: &ColumnGraph,
    t: &Target,
    tables: &BTreeSet<DatasetId>,
    relevant: &BTreeSet<usize>,
    rows: impl Iterator<Item = ProcessId>,
) -> Vec<Open> {
    let net = Net {
        g,
        asked: t,
        starts: g
            .texts
            .processes_by_source(&|p| g.processes[p as usize].line),
    };
    let noted = |i: usize| relevant.contains(&i);
    // Code first, then what is only said in comments.
    let free = |name: &str| -> (Vec<Mention>, Vec<Mention>) {
        let lower = name.trim().to_lowercase();
        let found = g.texts.find(name, &longer(g, &lower));
        g.texts
            .unexplained(&lower, net.not_the_format(found, &lower), &noted)
    };
    let (code, mut remarks) = free(&t.column);
    let on = |m: &Mention| {
        let s = &g.texts.sources[m.source as usize];
        (m.source, s.line_at(m.at))
    };
    // A line is listed once; one long line is many places.
    let listed: BTreeSet<(SourceId, u32)> = code
        .iter()
        .map(&on)
        .filter(|(s, line)| g.texts.sources[*s as usize].line(*line).len() <= LONG_LINE)
        .collect();
    let mut out = net.columns(code);

    let mut spoken: BTreeSet<ResourceKey> = rows
        .filter_map(|p| g.processes[p as usize].item.clone())
        .collect();
    let mut by_item: BTreeMap<Owner, Vec<Mention>> = BTreeMap::new();
    let mut names: Vec<String> = Vec::new();
    // The table asked about goes first.
    for d in std::iter::once(&t.dataset).chain(tables) {
        let d = &g.datasets[*d as usize];
        let name = d.name.to_lowercase();
        if matches!(d.kind, DatasetKind::Table | DatasetKind::View) && !names.contains(&name) {
            names.push(name);
        }
    }
    let mut named_only = Vec::new();
    for name in names.iter().take(TABLES) {
        let (code, comments) = free(name);
        // A report reads a model, never a table of a lakehouse.
        let report = |m: &Mention| {
            g.item(&g.texts.sources[m.source as usize].item)
                .is_some_and(|i| i.item_type == ItemType::Report)
        };
        for m in code
            .into_iter()
            .filter(|m| !report(m) && !listed.contains(&on(m)))
        {
            by_item.entry(net.owner(m)).or_default().push(m);
        }
        named_only.extend(comments.into_iter().filter(|m| !report(m)));
    }
    for (owner, mut list) in by_item {
        list.sort_unstable();
        let row = net.together(&owner, UnknownReason::TableMentioned, &list);
        out.push((owner.0, row));
    }
    if names.len() > TABLES {
        // Said, so that the end of the search is not taken for its result.
        let key = ResourceKey {
            workspace_id: String::new(),
            item_id: String::new(),
        };
        let row = Open {
            reason: UnknownReason::Limit,
            label: g.dataset_label(t.dataset),
            path: String::new(),
            line: 0,
            subject: format!("{}, \u{2026}", names[TABLES]),
            count: names.len() - TABLES,
            places: names[TABLES..].iter().take(PLACES).cloned().collect(),
            same: 0,
        };
        out.push((key, row));
    }
    let mut by_item: BTreeMap<Owner, Vec<Mention>> = BTreeMap::new();
    for m in net.patterns(tables, &noted) {
        by_item.entry(net.owner(m)).or_default().push(m);
    }
    for (owner, list) in by_item {
        let row = net.together(&owner, UnknownReason::Ambiguous, &list);
        out.push((owner.0, row));
    }
    let named: BTreeSet<ResourceKey> = out.iter().map(|(k, _)| k.clone()).collect();
    for (item, row) in net.dropped(tables) {
        if !named.contains(&item) {
            out.push((item, row));
        }
    }
    spoken.extend(out.iter().map(|(k, _)| k.clone()));
    // A comment that names a table adds nothing where code already does.
    named_only.retain(|m| !spoken.contains(&g.texts.sources[m.source as usize].item));
    remarks.extend(named_only);
    let mut by_item: BTreeMap<Owner, Vec<Mention>> = BTreeMap::new();
    for m in remarks {
        by_item.entry(net.owner(m)).or_default().push(m);
    }
    for (owner, mut list) in by_item {
        list.sort_unstable();
        let row = net.together(&owner, UnknownReason::OnlyInComments, &list);
        out.push((owner.0, row));
    }
    out.into_iter().map(|(_, o)| o).collect()
}

/// An item, or one file that belongs to none.
type Owner = (ResourceKey, Option<SourceId>);

/// `Tables/{t}` in an f-string is any table, unlike `Tables/{a,b}`.
fn any_value(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(from) = rest.find('{') {
        let end = rest[from..].find('}').map_or(rest.len(), |n| from + n + 1);
        out.push_str(&rest[..from]);
        out.push_str(if rest[from..end].contains(',') {
            &rest[from..end]
        } else {
            "*"
        });
        rest = &rest[end..];
    }
    out + rest
}

/// Names seen in the graph that contain this one as a word.
fn longer(g: &ColumnGraph, name: &str) -> Vec<String> {
    let all = g
        .nodes
        .iter()
        .map(|n| &n.name)
        .chain(g.datasets.iter().map(|d| &d.name));
    let mut out: BTreeSet<String> = BTreeSet::new();
    for n in all {
        if n.len() > name.len() && n.contains([' ', '-', '.', '/', '(', '%', '#']) {
            let lower = n.trim().to_lowercase();
            // A file's path is not a longer spelling of a column in it.
            if lower.len() > name.len() && !lower.contains('/') && lower.contains(name) {
                out.insert(lower);
            }
        }
    }
    out.into_iter().collect()
}

/// Up to `chars` characters on both sides of `at`.
fn around(text: &str, at: usize, chars: usize) -> (usize, usize) {
    let before = text[..at].char_indices().rev().take(chars).last();
    let after = text[at..].char_indices().nth(chars);
    (
        before.map_or(at, |(i, _)| i),
        after.map_or(text.len(), |(i, _)| at + i),
    )
}

/// A line, or what is around `at` when it is long.
fn window(text: &str, at: usize) -> String {
    const LINE: usize = 160;
    if text.len() <= LINE {
        return super::graph::shorten(text);
    }
    let start = around(text, at, 60).0;
    let end = around(text, at, 100).1;
    let cut = |yes: bool| if yes { "\u{2026}" } else { "" };
    format!(
        "{}{}{}",
        cut(start > 0),
        super::graph::shorten(&text[start..end]),
        cut(end < text.len())
    )
}

impl Net<'_> {
    fn owner(&self, m: Mention) -> Owner {
        let item = &self.g.texts.sources[m.source as usize].item;
        (item.clone(), item.item_id.is_empty().then_some(m.source))
    }

    /// Without the places where the word is a property of a Fabric file.
    fn not_the_format(&self, found: Vec<Mention>, name: &str) -> Vec<Mention> {
        let mut keys: BTreeMap<SourceId, Vec<Range<u32>>> = BTreeMap::new();
        found
            .into_iter()
            .filter(|m| {
                let at = keys.entry(m.source).or_insert_with(|| {
                    let s = &self.g.texts.sources[m.source as usize];
                    let of = self.g.item(&s.item).map(|i| &i.item_type);
                    match of {
                        Some(t) => not_names(&s.path, &s.text, name, t),
                        None => Vec::new(),
                    }
                });
                let n = at.partition_point(|r| r.start <= m.at);
                n == 0 || at[n - 1].end <= m.at
            })
            .collect()
    }

    fn columns(&self, found: Vec<Mention>) -> Vec<(ResourceKey, Open)> {
        let texts = &self.g.texts;
        let mut lines: BTreeSet<(SourceId, u32)> = BTreeSet::new();
        let mut by_item: BTreeMap<Owner, Vec<Mention>> = BTreeMap::new();
        for m in found {
            let s = &texts.sources[m.source as usize];
            let line = s.line_at(m.at);
            // Twice on one line is one place, unless the file is one line.
            if s.line(line).len() > LONG_LINE || lines.insert((m.source, line)) {
                by_item.entry(self.owner(m)).or_default().push(m);
            }
        }
        let total: usize = by_item.values().map(Vec::len).sum();
        let mut out = Vec::new();
        for (owner, list) in by_item {
            if list.len() > PER_ITEM || total > IN_ALL {
                let row = self.together(&owner, UnknownReason::Mentioned, &list);
                out.push((owner.0, row));
            } else {
                for m in list {
                    out.push((owner.0.clone(), self.one(UnknownReason::Mentioned, m)));
                }
            }
        }
        out
    }

    fn item_label(&self, (item, file): &Owner) -> String {
        if let Some(file) = file {
            return self.g.texts.sources[*file as usize].path.clone();
        }
        self.g
            .item(item)
            .map_or_else(|| item.item_id.clone(), GraphItem::label)
    }

    fn one(&self, reason: UnknownReason, m: Mention) -> Open {
        let s = &self.g.texts.sources[m.source as usize];
        let line = s.line_at(m.at);
        // The code it belongs to, when only one piece starts there.
        let owner = self.starts.get(&m.source).and_then(|list| {
            let n = list.partition_point(|(l, _)| *l <= line);
            let (at, p) = *list.get(n.checked_sub(1)?)?;
            let alone = n < 2 || list[n - 2].0 != at;
            alone.then_some(p)
        });
        let (subject, same) = self.excerpt(m, reason == UnknownReason::OnlyInComments);
        Open {
            reason,
            label: owner.map_or_else(
                || self.item_label(&self.owner(m)),
                |p| self.g.process_label(p),
            ),
            path: s.path.clone(),
            line,
            subject,
            count: 1,
            places: Vec::new(),
            same,
        }
    }

    fn together(&self, owner: &Owner, reason: UnknownReason, list: &[Mention]) -> Open {
        let mut row = self.one(reason, list[0]);
        if list.len() > 1 {
            row.label = self.item_label(owner);
            row.count = list.len();
            for m in list {
                let s = &self.g.texts.sources[m.source as usize];
                let place = if s.path.is_empty() {
                    s.line_at(m.at).to_string()
                } else {
                    format!("{}:{}", s.path, s.line_at(m.at))
                };
                if row.places.last() != Some(&place) && row.places.len() < PLACES {
                    row.places.push(place);
                }
            }
        }
        row
    }

    /// The line, or the part of it around the name, as it may be shown, and
    /// a number that tells it apart from others that show the same.
    fn excerpt(&self, m: Mention, comment: bool) -> (String, u64) {
        /// A definition can be one line of megabytes.
        const NEAR: usize = 2_000;
        let s = &self.g.texts.sources[m.source as usize];
        let line = s.line(s.line_at(m.at));
        let (from, to) = (line.start as usize, (line.end as usize).min(s.text.len()));
        let line = &s.text[from..to];
        let at = m.at as usize - from;
        let (start, end) = around(line, at, NEAR);
        let near = &line[start..end];
        let raw = window(near, at - start);
        // Hidden before it is cut to size: half a value is not seen as one.
        let shown = self.g.mention_to_show(
            (self.asked.dataset, self.asked.column.as_str()),
            (m.source, (from + start) as u32..(from + end) as u32),
            start > 0,
            comment,
        );
        let number = super::hide::number(&raw);
        if shown == near {
            return (raw, number);
        }
        let name = near[at - start..]
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or_default();
        // The same one of several: what is far from it may be cut in half.
        let nth = near[..at - start].matches(name).count();
        let found = shown.match_indices(name).take(nth + 1).last();
        (window(&shown, found.map_or(0, |(i, _)| i)), number)
    }

    /// Paths such as `Tables/dbo/*` that take in one of the tables without
    /// naming it, in code of any kind, where no other row speaks for them.
    fn patterns(
        &self,
        tables: &BTreeSet<DatasetId>,
        noted: &dyn Fn(usize) -> bool,
    ) -> Vec<Mention> {
        const FOLDER: &str = "Tables";
        let ends = |c: char| c.is_whitespace() || "\"'`();,<>|\\".contains(c);
        let mut out = Vec::new();
        for (i, s) in self.g.texts.sources.iter().enumerate() {
            let lower = s.path.to_ascii_lowercase();
            // Settings name the folder itself all the time.
            let settings = lower.ends_with(".json") || lower.ends_with(".tmdl");
            let mut aside: Option<Vec<Range<u32>>> = None;
            for (at, _) in s.text.match_indices(FOLDER) {
                let from = s.text[..at].rfind(ends).map_or(0, |n| {
                    n + s.text[n..].chars().next().map_or(1, char::len_utf8)
                });
                let rest = &s.text[at..];
                // The comma in `{orders,returns}` does not end the path.
                let mut braces = 0usize;
                let end = rest.find(|c: char| {
                    match c {
                        '{' => braces += 1,
                        '}' => braces = braces.saturating_sub(1),
                        _ => {}
                    }
                    ends(c) && (c != ',' || braces == 0)
                });
                let to = at + end.unwrap_or(rest.len());
                let (before, after) = (&s.text[from..at], &s.text[at + FOLDER.len()..to]);
                // `load("Tables")`, but not the word in a text.
                let alone = before.is_empty()
                    && after.is_empty()
                    && !settings
                    && s.text[..at].ends_with(['"', '\''])
                    && s.text[to..].starts_with(['"', '\'', '\\']);
                let folder = alone
                    || (before.is_empty() || before.ends_with('/')) && after.starts_with('/')
                    || before.ends_with('/') && after.is_empty();
                if !folder || settings && !after.contains(WILD) {
                    continue;
                }
                let m = Mention {
                    source: i as SourceId,
                    at: at as u32,
                };
                let path = any_value(&s.text[from..to]);
                // `Tables/sales` may be a schema with every table in it.
                let schema = || match after.trim_matches('/') {
                    "" => None,
                    name if name.contains('/') => None,
                    name => Some(vec![name.to_lowercase()]),
                };
                let Some(parts) = wild_path(&path).or_else(schema) else {
                    continue;
                };
                let path = WildPath {
                    unknown: 0,
                    place: None,
                    parts,
                };
                let items = self.items_called(before);
                let fits = tables.iter().any(|d| {
                    let d = &self.g.datasets[*d as usize];
                    let here = match &d.place {
                        Place::Item(k) => items.is_empty() || items.contains(&k),
                        Place::External(_) => items.is_empty(),
                    };
                    here && path.takes_in(d)
                        && !after.to_lowercase().contains(&d.name.to_lowercase())
                });
                if !fits || self.g.texts.spoken_for(m, noted) {
                    continue;
                }
                let aside = aside.get_or_insert_with(|| remarks_in(&s.path, &s.text));
                if !aside.iter().any(|r| r.contains(&m.at)) {
                    out.push(m);
                }
            }
        }
        out
    }

    /// The items a OneLake address means: `…/Silver.Lakehouse/`, or an ID.
    fn items_called(&self, before: &str) -> Vec<&ResourceKey> {
        let Some(last) = before
            .contains("://")
            .then(|| before.trim_end_matches('/').rsplit('/').next())
            .flatten()
        else {
            return Vec::new();
        };
        let bare = last.rsplit_once('.').map_or(last, |(name, _)| name);
        self.g
            .items
            .iter()
            .filter(|i| {
                i.key.item_id.eq_ignore_ascii_case(last) || i.name.eq_ignore_ascii_case(bare)
            })
            .map(|i| &i.key)
            .collect()
    }

    /// Items that open one of the tables and then do nothing this shows.
    fn dropped(&self, tables: &BTreeSet<DatasetId>) -> Vec<(ResourceKey, Open)> {
        let g = self.g;
        let item = |p: ProcessId| g.processes[p as usize].item.as_ref();
        let of = |n: u32| g.nodes[n as usize].dataset;
        let mut used: BTreeSet<(Option<&ResourceKey>, DatasetId)> = BTreeSet::new();
        used.extend(g.uses.iter().map(|u| (item(u.process), of(u.node))));
        for e in &g.edges {
            used.insert((item(e.process), of(e.from)));
            used.insert((item(e.process), of(e.to)));
        }
        for p in &g.star_passes {
            used.insert((item(p.process), p.from));
            used.insert((item(p.process), p.to));
        }
        used.extend(g.texts.settled.iter().map(|(p, d)| (item(*p), *d)));
        for u in &g.unknowns {
            let who = item(u.process);
            used.extend(u.tables.iter().chain(&u.target).map(|d| (who, *d)));
            used.extend(u.candidates.iter().map(|n| (who, of(*n))));
        }
        let mut out: BTreeMap<ResourceKey, Open> = BTreeMap::new();
        for (p, d, line) in &g.texts.touches {
            let Some(key) = item(*p) else { continue };
            if !tables.contains(d) || used.contains(&(Some(key), *d)) {
                continue;
            }
            out.entry(key.clone()).or_insert_with(|| Open {
                reason: UnknownReason::TableMentioned,
                label: g.process_label(*p),
                path: g.processes[*p as usize].path.clone(),
                line: *line,
                subject: g.dataset_label(*d),
                count: 1,
                places: Vec::new(),
                same: 0,
            });
        }
        out.into_iter().collect()
    }
}
