//! The safety net under every reader: the text of each definition is kept,
//! and a name in it that no reader resolved and no note covers is reported.
//!
//! A reader can only follow the code it knows. Searching the plain text
//! afterwards means that code nobody thought of still shows up as "mentioned
//! here, not followed" instead of disappearing from the answer.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use super::graph::{DatasetId, ProcessId};
use super::lit::Bit;
use super::remarks::remarks_in;
use crate::model::ResourceKey;

pub type SourceId = u32;

/// Accounted-for places kept. Past this more is listed, never less.
const MAX_SEEN: usize = 4_000_000;
/// A site that stands for every place in its range.
pub const ALL: u32 = u32::MAX;
/// Times text is unescaped: JSON inside JSON inside JSON.
const LAYERS: usize = 3;

/// One text that was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub item: ResourceKey,
    pub path: String,
    pub text: Arc<str>,
    /// Where each line starts.
    lines: Vec<u32>,
}

impl Source {
    pub fn line_at(&self, at: u32) -> u32 {
        self.lines.partition_point(|start| *start <= at).max(1) as u32
    }

    pub fn line(&self, line: u32) -> Range<u32> {
        let from = self
            .lines
            .get((line.max(1) - 1) as usize)
            .copied()
            .unwrap_or(self.text.len() as u32);
        let to = self
            .lines
            .get(line.max(1) as usize)
            .copied()
            .unwrap_or(self.text.len() as u32 + 1);
        from..to
    }
}

/// The part of a source being read, when a line is too coarse or too fine:
/// one Python statement, one JSON value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub from: u32,
    pub to: u32,
    /// Lines inside it are real lines of the file.
    pub exact: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Owned {
    from: u32,
    to: u32,
    /// Index into `Texts::names`.
    names: usize,
}

/// What was read and which names in it are explained.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Texts {
    pub sources: Vec<Source>,
    by_path: HashMap<(ResourceKey, String), SourceId>,
    of_process: HashMap<ProcessId, SourceId>,
    /// `(source, from, to, site)` of what was resolved, by lowercase name.
    seen: HashMap<String, BTreeSet<(SourceId, u32, u32, u32)>>,
    /// The same for what was read from something unknown.
    missed: HashMap<String, BTreeSet<(SourceId, u32, u32, u32)>>,
    count: usize,
    owned: HashMap<SourceId, Vec<Owned>>,
    names: Vec<BTreeSet<String>>,
    /// There was no room for some text, though its code was read.
    pub missing: bool,
    /// By source: `(from, to, index of the unknown)`.
    gaps: HashMap<SourceId, Vec<(u32, u32, usize)>>,
    /// Tables that code opened, whether or not it then did anything.
    pub touches: BTreeSet<(ProcessId, DatasetId, u32)>,
    /// Tables code opened for something no column matters to.
    pub settled: BTreeSet<(ProcessId, DatasetId)>,
}

/// One place a name is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mention {
    pub source: SourceId,
    pub at: u32,
}

impl Texts {
    pub fn add(&mut self, item: ResourceKey, path: &str, text: Arc<str>) -> SourceId {
        let id = self.sources.len() as SourceId;
        let lines = std::iter::once(0)
            .chain(
                text.bytes()
                    .enumerate()
                    .filter(|(_, b)| *b == b'\n')
                    .map(|(i, _)| i as u32 + 1),
            )
            .collect();
        if !path.is_empty() {
            self.by_path.insert((item.clone(), path.to_string()), id);
        }
        self.sources.push(Source {
            item,
            path: path.to_string(),
            text,
            lines,
        });
        id
    }

    pub fn find_source(&self, item: &ResourceKey, path: &str) -> Option<SourceId> {
        self.by_path.get(&(item.clone(), path.to_string())).copied()
    }

    pub fn bind(&mut self, process: ProcessId, source: SourceId) {
        self.of_process.insert(process, source);
    }

    pub fn source_of(&self, process: ProcessId) -> Option<SourceId> {
        self.of_process.get(&process).copied()
    }

    /// Bytes a reader at `line` stands for.
    pub fn place(&self, source: SourceId, line: u32, extent: Option<Extent>) -> Range<u32> {
        let own = self.sources[source as usize].line(line);
        match extent {
            Some(e) if e.exact && own.start < e.to && own.end > e.from => own,
            Some(e) => e.from..e.to,
            None => own,
        }
    }

    /// Bytes of the token a piece of a value came from.
    pub fn bit(&self, source: SourceId, b: &Bit) -> Range<u32> {
        match b.fixed {
            Some(e) => e.from..e.to,
            None => {
                let s = &self.sources[source as usize];
                s.line(b.line).start..s.line(b.end.max(b.line)).end
            }
        }
    }

    pub fn mark(&mut self, source: SourceId, name: &str, at: Range<u32>, site: u32, known: bool) {
        if known && self.count >= MAX_SEEN {
            return;
        }
        let set = if known {
            &mut self.seen
        } else {
            &mut self.missed
        };
        let places = set.entry(fold(name)).or_default();
        self.count += usize::from(places.insert((source, at.start, at.end, site)));
    }

    /// Any of `names` inside `at` is that thing itself.
    pub fn own(&mut self, names: BTreeSet<String>) -> usize {
        self.names.push(names.iter().map(|n| fold(n)).collect());
        self.names.len() - 1
    }

    pub fn own_in(&mut self, source: SourceId, at: Range<u32>, names: usize) {
        self.owned.entry(source).or_default().push(Owned {
            from: at.start,
            to: at.end,
            names,
        });
    }

    /// The mentions nothing says anything about, code first and then those
    /// in comments.
    ///
    /// A part of a text where a name stands three times is explained when it
    /// was resolved at three places of it. When it was resolved at fewer, it
    /// is not known here which ones were not, so all of them are left.
    pub fn unexplained(
        &self,
        name: &str,
        found: Vec<Mention>,
        noted: &dyn Fn(usize) -> bool,
    ) -> (Vec<Mention>, Vec<Mention>) {
        let name = fold(name);
        let mut by_source: BTreeMap<SourceId, Vec<u32>> = BTreeMap::new();
        for m in found {
            by_source.entry(m.source).or_default().push(m.at);
        }
        let (mut code, mut remarks) = (Vec::new(), Vec::new());
        for (source, mut at) in by_source {
            at.sort_unstable();
            at.dedup();
            let owned = self.owned.get(&source).into_iter().flatten();
            let owned = owned.filter(|o| self.names[o.names].contains(&name));
            let gaps = self.gaps.get(&source).into_iter().flatten();
            let gaps = gaps.filter(|(_, _, i)| noted(*i));
            let clear: Vec<(u32, u32)> = owned
                .map(|o| (o.from, o.to))
                .chain(gaps.map(|(from, to, _)| (*from, *to)))
                .collect();
            at.retain(|m| !clear.iter().any(|(from, to)| (*from..*to).contains(m)));
            if at.is_empty() {
                continue;
            }
            let s = &self.sources[source as usize];
            let aside = remarks_in(&s.path, &s.text);
            let (spoken, mut at): (Vec<u32>, Vec<u32>) = at.into_iter().partition(|m| {
                let n = aside.partition_point(|r| r.start <= *m);
                n > 0 && aside[n - 1].contains(m)
            });
            let sites = |set: &HashMap<String, BTreeSet<(SourceId, u32, u32, u32)>>| {
                let mut by: BTreeMap<(u32, u32), BTreeSet<u32>> = BTreeMap::new();
                for (_, from, to, site) in set
                    .get(&name)
                    .into_iter()
                    .flat_map(|p| p.range((source, 0, 0, 0)..(source + 1, 0, 0, 0)))
                {
                    by.entry((*from, *to)).or_default().insert(*site);
                }
                by
            };
            let missed = sites(&self.missed);
            let mut seen = sites(&self.seen);
            for (range, sites) in &mut seen {
                if let Some(not) = missed.get(range) {
                    sites.retain(|s| !not.contains(s));
                }
            }
            let mut around = Vec::new();
            for (&(from, to), sites) in &seen {
                if sites.contains(&ALL) {
                    at.retain(|m| !(from..to).contains(m));
                    around.push((from, to));
                }
            }
            // What is said about a small part also counts for the larger one
            // around it.
            let every = at.clone();
            for &(from, to) in seen.keys() {
                let a = every.partition_point(|m| *m < from);
                let b = every.partition_point(|m| *m < to);
                let mut within: BTreeSet<u32> = BTreeSet::new();
                for (_, sites) in seen
                    .range((from, 0)..(to, 0))
                    .filter(|((_, end), _)| *end <= to)
                {
                    within.extend(sites.iter().filter(|s| **s != ALL));
                    if within.len() >= b - a {
                        break;
                    }
                }
                if b - a <= within.len() {
                    let inside: BTreeSet<u32> = every[a..b].iter().copied().collect();
                    at.retain(|m| !inside.contains(m));
                    around.push((from, to));
                }
            }
            code.extend(at.into_iter().map(|at| Mention { source, at }));
            remarks.extend(
                spoken
                    .into_iter()
                    .filter(|m| !around.iter().any(|(from, to)| (*from..*to).contains(m)))
                    .map(|at| Mention { source, at }),
            );
        }
        (code, remarks)
    }

    /// Unknown number `unknown` speaks for this part of a source.
    pub fn cover(&mut self, source: SourceId, at: Range<u32>, unknown: usize) {
        self.gaps
            .entry(source)
            .or_default()
            .push((at.start, at.end, unknown));
    }

    /// Whether one of these rows speaks for this place already.
    pub fn spoken_for(&self, m: Mention, noted: &dyn Fn(usize) -> bool) -> bool {
        self.gaps
            .get(&m.source)
            .into_iter()
            .flatten()
            .any(|(from, to, i)| (*from..*to).contains(&m.at) && noted(*i))
    }

    /// Every place `name` is written as a whole word. `longer` are names
    /// that contain it (`Region Name` for `Region`): a hit inside one of
    /// those is the longer name.
    pub fn find(&self, name: &str, longer: &[String]) -> Vec<Mention> {
        let mut out = Vec::new();
        let Some(word) = Word::new(name) else {
            return out;
        };
        let longer: Vec<Word> = longer.iter().filter_map(|n| Word::new(n)).collect();
        for (i, s) in self.sources.iter().enumerate() {
            let python = [".py", ".ipynb"].iter().any(|e| s.path.ends_with(e));
            for at in places(&s.text, &word, &longer, python) {
                out.push(Mention {
                    source: i as SourceId,
                    at,
                });
            }
        }
        out
    }

    /// Whether `name` is written anywhere at all.
    pub fn names(&self, name: &str) -> bool {
        Word::new(name).is_some_and(|w| {
            self.sources
                .iter()
                .any(|s| !places(&s.text, &w, &[], false).is_empty())
        })
    }

    /// The process a place belongs to: the last one that starts before it.
    pub fn processes_by_source(
        &self,
        line_of: &dyn Fn(ProcessId) -> u32,
    ) -> BTreeMap<SourceId, Vec<(u32, ProcessId)>> {
        let mut out: BTreeMap<SourceId, Vec<(u32, ProcessId)>> = BTreeMap::new();
        for (p, s) in &self.of_process {
            out.entry(*s).or_default().push((line_of(*p), *p));
        }
        for list in out.values_mut() {
            list.sort_unstable();
        }
        out
    }
}

/// A name as names are compared: one spelling for every way Unicode has to
/// write the same characters, in lowercase. The dot that `\u{130}` leaves
/// behind in lowercase is not kept, so `\u{130}l` and `il` are one name.
fn fold(name: &str) -> String {
    let name = name.trim();
    if name.is_ascii() {
        return name.to_lowercase();
    }
    let lower = name.nfkc().collect::<String>().to_lowercase();
    lower.nfkc().filter(|c| *c != '\u{307}').collect()
}

/// The text with every character in its plain form, and where each byte came
/// from. `None` when that is how it is written.
fn plain(text: &str) -> Option<(String, Vec<u32>)> {
    if text.is_ascii() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if c.is_ascii() && chars.peek().is_none_or(|(_, c)| c.is_ascii()) {
            out.push(c);
            map.push(at as u32);
            continue;
        }
        let mut end = at + c.len_utf8();
        while let Some((_, m)) = chars.next_if(|(_, c)| is_combining_mark(*c)) {
            end += m.len_utf8();
        }
        for c in text[at..end].nfkc() {
            out.push(c);
            map.extend(std::iter::repeat_n(at as u32, c.len_utf8()));
        }
    }
    map.push(text.len() as u32);
    (out != text).then_some((out, map))
}

/// A name to look for, folded to lowercase.
struct Word {
    chars: Vec<char>,
    ascii: bool,
}

impl Word {
    fn new(name: &str) -> Option<Self> {
        let folded = fold(name);
        // Runs of blanks in a name match runs of blanks in the text.
        let mut chars: Vec<char> = Vec::new();
        for c in folded.chars() {
            let c = if c.is_whitespace() { ' ' } else { c };
            if c != ' ' || chars.last() != Some(&' ') {
                chars.push(c);
            }
        }
        (!chars.is_empty()).then(|| Self {
            ascii: folded.is_ascii(),
            chars,
        })
    }

    /// Whether the name, without quotes around it, is a sum, a field or the
    /// like, and not one name.
    fn reads_as_expression(&self) -> bool {
        self.chars
            .iter()
            .any(|c| !c.is_alphanumeric() && !matches!(c, '_' | ' '))
    }

    /// Where the word ends when it starts at `at`.
    fn matches(&self, text: &str, at: usize) -> Option<usize> {
        let mut end = at;
        let mut rest = text[at..].chars();
        let mut i = 0;
        while i < self.chars.len() {
            let c = rest.next()?;
            end += c.len_utf8();
            if self.chars[i] == ' ' {
                if !c.is_whitespace() {
                    return None;
                }
                while let Some(more) = rest.clone().next().filter(|c| c.is_whitespace()) {
                    end += more.len_utf8();
                    rest.next();
                }
                i += 1;
                continue;
            }
            for low in c.to_lowercase().filter(|c| *c != '\u{307}') {
                if self.chars.get(i) != Some(&low) {
                    return None;
                }
                i += 1;
            }
        }
        Some(end)
    }

    /// Every whole-word place in `text`.
    fn all(&self, text: &str) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let first = self.chars[0];
        let last = self.chars[self.chars.len() - 1];
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let mut check = |at: usize| {
            let Some(end) = self.matches(text, at) else {
                return;
            };
            // Only as far back as one character: a long line is one string.
            let before = text[..at].chars().next_back();
            let after = text[end..].chars().next();
            if word(first) && before.is_some_and(|c| word(c) || c == '@')
                || word(last) && after.is_some_and(word)
            {
                return;
            }
            out.push(at..end);
        };
        if self.ascii && first.is_ascii() {
            let bytes = text.as_bytes();
            let (low, high) = (first as u8, first.to_ascii_uppercase() as u8);
            let second = self.chars.get(1).filter(|c| **c != ' ').map(|c| *c as u8);
            for (i, b) in bytes.iter().enumerate() {
                if (*b == low || *b == high)
                    && second.is_none_or(|s| {
                        bytes
                            .get(i + 1)
                            .is_some_and(|b| b.to_ascii_lowercase() == s)
                    })
                {
                    check(i);
                }
            }
        } else {
            for (i, c) in text.char_indices() {
                if c.to_lowercase().next() == Some(first) {
                    check(i);
                }
            }
        }
        out
    }
}

/// Byte offsets in `text` where the word stands, as written and as it reads
/// once escapes are undone.
fn places(text: &str, word: &Word, longer: &[Word], python: bool) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    // Offset in the layer to offset in the file.
    let (mut layer, mut map) = match plain(text) {
        Some((text, map)) => (Cow::Owned(text), Some(map)),
        None => (Cow::Borrowed(text), None),
    };
    for _ in 0..=LAYERS {
        let hits = word.all(&layer);
        if !hits.is_empty() {
            let text_of: &str = &layer;
            let covered: Vec<Range<usize>> = longer
                .iter()
                .flat_map(|w| {
                    let expression = python && w.reads_as_expression();
                    w.all(&layer).into_iter().filter(move |r| {
                        stands_alone(text_of, r) && !(expression && in_code_string(text_of, r))
                    })
                })
                .collect();
            for h in hits {
                if covered.iter().any(|c| c.start <= h.start && h.end <= c.end) {
                    continue;
                }
                out.insert(map.as_ref().map_or(h.start as u32, |m| m[h.start]));
            }
        }
        let Some((next, offsets)) = unescape(&layer) else {
            break;
        };
        map = Some(match map {
            None => offsets,
            Some(m) => offsets.iter().map(|o| m[*o as usize]).collect(),
        });
        layer = Cow::Owned(next);
    }
    out
}

/// A longer name counts only where nothing else can be meant: in quotes or
/// brackets, or as all of a value. `Region-id` elsewhere is a difference.
fn stands_alone(text: &str, at: &Range<usize>) -> bool {
    let before = text[..at.start].trim_end_matches([' ', '\t']);
    let after = text[at.end..].trim_start_matches([' ', '\t', '\r']);
    let open = before.chars().next_back();
    let close = after.chars().next();
    let quoted = |c: Option<char>| c.is_some_and(|c| "\"'`[]\\&".contains(c));
    quoted(open) && quoted(close)
        || open.is_none_or(|c| ":=\n".contains(c)) && close.is_none_or(|c| c == '\n')
}

/// A Python string can be an expression: `expr("Region-id")` subtracts, and
/// `col("Region.x")` is a field of `Region`. Backticks settle it, and so does
/// a subscript, except for the field.
fn in_code_string(text: &str, at: &Range<usize>) -> bool {
    let quotes = |c: char| matches!(c, '"' | '\'' | '\\');
    let before = text[..at.start].trim_end_matches([' ', '\t']);
    let after = text[at.end..].trim_start_matches([' ', '\t']);
    if !before.ends_with(quotes) || !after.starts_with(quotes) {
        return false;
    }
    let subscript = before
        .trim_end_matches(quotes)
        .trim_end_matches([' ', '\t'])
        .ends_with('[')
        && after
            .trim_start_matches(quotes)
            .trim_start_matches([' ', '\t'])
            .starts_with(']');
    !subscript || text[at.clone()].contains('.')
}

/// Undoes one layer of what formats do to names: JSON and Python escapes,
/// XML entities, `%20`, `_x0020_` and doubled closers. `None` when there is
/// nothing to undo. The second part maps each byte to where it came from.
fn unescape(text: &str) -> Option<(String, Vec<u32>)> {
    let bytes = text.as_bytes();
    if !bytes
        .iter()
        .any(|b| matches!(b, b'\\' | b'&' | b'%' | b'#' | b']' | b'"' | b'\'' | b'`'))
        && !text.contains("_x")
    {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len());
    let mut changed = false;
    let mut i = 0;
    let hex = |from: usize, len: usize| {
        text.get(from..from + len)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| u32::from_str_radix(h, 16).ok())
    };
    while i < bytes.len() {
        let undone: Option<(Cow<'_, str>, usize)> = match bytes[i] {
            b'\\' => match bytes.get(i + 1) {
                Some(b'n' | b'r' | b't' | b'f' | b'b') => Some((" ".into(), 2)),
                // Python: the line goes on.
                Some(b'\n') => Some(("".into(), 2)),
                Some(b'\r') if bytes.get(i + 2) == Some(&b'\n') => Some(("".into(), 3)),
                Some(b'0'..=b'3') => text
                    .get(i + 1..i + 4)
                    .and_then(|o| u32::from_str_radix(o, 8).ok())
                    .and_then(char::from_u32)
                    .map(|c| (c.to_string().into(), 4)),
                Some(b'U') => hex(i + 2, 8)
                    .and_then(char::from_u32)
                    .map(|c| (c.to_string().into(), 10)),
                Some(b'N') => named_letter(&text[i..]),
                Some(q @ (b'"' | b'\'' | b'/' | b'\\' | b'`')) => {
                    Some(((*q as char).to_string().into(), 2))
                }
                Some(b'u') => match hex(i + 2, 4) {
                    Some(high @ 0xD800..=0xDBFF) => (bytes.get(i + 6..i + 8) == Some(b"\\u"))
                        .then(|| hex(i + 8, 4))
                        .flatten()
                        .filter(|low| (0xDC00..=0xDFFF).contains(low))
                        .and_then(|low| {
                            char::from_u32(0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00))
                        })
                        .map(|c| (c.to_string().into(), 12)),
                    Some(n) => char::from_u32(n).map(|c| (c.to_string().into(), 6)),
                    None => None,
                },
                Some(b'x') => hex(i + 2, 2)
                    .and_then(char::from_u32)
                    .map(|c| (c.to_string().into(), 4)),
                _ => None,
            },
            b'&' => entity(&text[i..]),
            b'%' => {
                // One UTF-8 character, however many bytes it takes.
                let mut raw = Vec::new();
                let mut at = i;
                while bytes.get(at) == Some(&b'%')
                    && raw.len() < 4
                    && let Some(b) = hex(at + 1, 2)
                {
                    raw.push(b as u8);
                    at += 3;
                    if std::str::from_utf8(&raw).is_ok() {
                        break;
                    }
                }
                std::str::from_utf8(&raw)
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(|s| (s.to_string().into(), at - i))
            }
            b'_' if bytes.get(i + 1) == Some(&b'x') && bytes.get(i + 6) == Some(&b'_') => {
                hex(i + 2, 4)
                    .and_then(char::from_u32)
                    .map(|c| (c.to_string().into(), 7))
            }
            b'#' if bytes.get(i + 1) == Some(&b'(') => m_escape(&text[i..]),
            b'"' | b'\'' if joined(&bytes[i..]).is_some() => {
                joined(&bytes[i..]).map(|len| ("".into(), len))
            }
            q @ (b']' | b'"' | b'\'' | b'`') if bytes.get(i + 1) == Some(&q) => {
                Some(((q as char).to_string().into(), 2))
            }
            _ => None,
        };
        match undone {
            Some((s, len)) => {
                changed = true;
                map.extend(std::iter::repeat_n(i as u32, s.len()));
                out.push_str(&s);
                i += len;
            }
            None => {
                let c = text[i..].chars().next()?;
                for k in 0..c.len_utf8() {
                    map.push((i + k) as u32);
                }
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    map.push(text.len() as u32);
    changed.then_some((out, map))
}

/// Two literals that make one text: `"Reg" "ion"`, `'Reg' + 'ion'`. Gives
/// the length from the closing quote through the opening one.
fn joined(b: &[u8]) -> Option<usize> {
    let mut i = 1;
    let mut plus = false;
    while let Some(c) = b.get(i) {
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => {}
            b'\\' if matches!(b.get(i + 1), Some(b'\r' | b'\n')) => {}
            b'+' | b'&' if !plus => plus = true,
            // N'…', r'…', f'…'
            b'N' | b'r' | b'f' | b'b' | b'u'
                if i > 1 && matches!(b.get(i + 1), Some(b'"' | b'\'')) => {}
            b'"' | b'\'' if i > 1 => return Some(i + 1),
            _ => return None,
        }
        i += 1;
        if i > 400 {
            return None;
        }
    }
    None
}

/// `\N{LATIN CAPITAL LETTER R}`
fn named_letter(text: &str) -> Option<(Cow<'static, str>, usize)> {
    let end = text.bytes().take(40).position(|b| b == b'}')?;
    let name = text.get(3..end)?.to_uppercase();
    let letter = name
        .strip_prefix("LATIN CAPITAL LETTER ")
        .or_else(|| name.strip_prefix("LATIN SMALL LETTER "))
        .filter(|l| l.len() == 1)?;
    Some((letter.to_string().into(), end + 1))
}

/// `#(0052)`, `#(lf)` and `#(cr,lf)` in M.
fn m_escape(text: &str) -> Option<(Cow<'static, str>, usize)> {
    let end = text.bytes().take(40).position(|b| b == b')')?;
    let mut out = String::new();
    for part in text.get(2..end)?.split(',') {
        out.push(match part.trim() {
            "lf" | "cr" | "tab" => ' ',
            "#" => '#',
            hex if hex.len() == 4 || hex.len() == 8 => {
                char::from_u32(u32::from_str_radix(hex, 16).ok()?)?
            }
            _ => return None,
        });
    }
    Some((out.into(), end + 1))
}

fn entity(text: &str) -> Option<(Cow<'static, str>, usize)> {
    let end = text.bytes().take(12).position(|b| b == b';')?;
    let name = &text[1..end];
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let n = name.strip_prefix('#')?;
            let n = match n.strip_prefix(['x', 'X']) {
                Some(h) => u32::from_str_radix(h, 16).ok()?,
                None => n.parse().ok()?,
            };
            char::from_u32(n)?
        }
    };
    Some((c.to_string().into(), end + 1))
}

/// Where every string and object of a JSON text stands, by pointer.
#[derive(Default)]
pub struct Spans {
    at: HashMap<String, Range<u32>>,
}

/// Values one JSON file may hold before the rest is placed as a whole.
const MAX_SPANS: usize = 200_000;

impl Spans {
    pub fn of(text: &str) -> Self {
        let mut s = Walker {
            text: text.as_bytes(),
            at: 0,
            out: Spans::default(),
        };
        s.value(&mut String::new(), 0);
        s.out
    }

    pub fn exact(&self, pointer: &str) -> Option<Range<u32>> {
        self.at.get(pointer).cloned()
    }

    /// The nearest value at or above a pointer.
    pub fn get(&self, pointer: &str) -> Option<Range<u32>> {
        let mut p = pointer;
        loop {
            if let Some(r) = self.at.get(p) {
                return Some(r.clone());
            }
            p = &p[..p.rfind('/')?];
        }
    }
}

struct Walker<'t> {
    text: &'t [u8],
    at: usize,
    out: Spans,
}

impl Walker<'_> {
    fn blanks(&mut self) {
        while self
            .text
            .get(self.at)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b',' || *b == b':')
        {
            self.at += 1;
        }
    }

    fn string(&mut self) -> Range<usize> {
        let from = self.at + 1;
        self.at = from;
        while let Some(b) = self.text.get(self.at) {
            match b {
                b'\\' => self.at += 2,
                b'"' => break,
                _ => self.at += 1,
            }
        }
        let to = self.at.min(self.text.len());
        self.at += 1;
        from.min(to)..to
    }

    fn value(&mut self, path: &mut String, depth: usize) {
        self.blanks();
        let from = self.at;
        let Some(b) = self.text.get(self.at) else {
            return;
        };
        match b {
            b'"' => {
                self.string();
            }
            b'{' | b'[' => {
                let object = *b == b'{';
                self.at += 1;
                let mut index = 0usize;
                loop {
                    self.blanks();
                    match self.text.get(self.at) {
                        None => break,
                        Some(b'}' | b']') => {
                            self.at += 1;
                            break;
                        }
                        Some(_) => {}
                    }
                    let kept = path.len();
                    path.push('/');
                    let before = self.at;
                    if object {
                        let key = self.string();
                        let raw = &self.text
                            [key.start.saturating_sub(1)..(key.end + 1).min(self.text.len())];
                        let key: String = serde_json::from_slice(raw).unwrap_or_default();
                        path.push_str(&key.replace('~', "~0").replace('/', "~1"));
                    } else {
                        path.push_str(&index.to_string());
                    }
                    index += 1;
                    if depth > 100 {
                        self.at = self.text.len();
                    } else {
                        self.value(path, depth + 1);
                    }
                    path.truncate(kept);
                    if self.at <= before {
                        self.at = before + 1;
                    }
                }
            }
            _ => {
                while self
                    .text
                    .get(self.at)
                    .is_some_and(|b| !matches!(b, b',' | b'}' | b']') && !b.is_ascii_whitespace())
                {
                    self.at += 1;
                }
            }
        }
        if self.out.at.len() < MAX_SPANS {
            self.out.at.insert(
                path.clone(),
                from as u32..self.at.min(self.text.len()) as u32,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, name: &str) -> Vec<String> {
        places(text, &Word::new(name).unwrap(), &[], false)
            .into_iter()
            .map(|at| text[at as usize..].chars().take(8).collect())
            .collect()
    }

    #[test]
    fn whole_words_only_and_any_case() {
        assert_eq!(
            found("region_id subregion REGION, x.Region", "region").len(),
            2
        );
        assert_eq!(
            found("[Region] `region` \"region\" 'region'", "region").len(),
            4
        );
        assert!(found("where region_x = @region", "region").is_empty());
    }

    #[test]
    fn escaped_names_are_found_where_they_stand() {
        for text in [
            r#"{"q":"select\nregion from t"}"#,
            r#"{"q":"\u0072egion"}"#,
            r#"{"q":"{\"q\":\"select\\nregion\"}"}"#,
            "&#114;egion",
            "%72egion",
            "a=%5Bregion%5D",
        ] {
            assert_eq!(found(text, "region").len(), 1, "{text}");
        }
        for text in [
            "[Net  Amount]",
            "Net%20Amount",
            "Net_x0020_Amount",
            "\"Net\\nAmount\"",
            "Net&nbsp;Amount",
        ] {
            assert_eq!(found(text, "Net Amount").len(), 1, "{text}");
        }
        assert_eq!(found("[Net]]Amount]", "Net]Amount").len(), 1);
        assert_eq!(found("straße STRAßE", "Straße").len(), 2);
        assert_eq!(found("区域 其他区域", "区域").len(), 1);
    }

    #[test]
    fn a_longer_name_is_not_the_shorter_one() {
        let word = Word::new("Region").unwrap();
        let longer = [Word::new("Region Name").unwrap()];
        assert_eq!(
            places("[Region Name] [Region]", &word, &longer, false).len(),
            1
        );
    }

    #[test]
    fn a_python_string_that_may_be_an_expression_is_not_the_longer_name() {
        let word = Word::new("Region").unwrap();
        let longer = ["Region.x", "Region-id", "Region Name"].map(|n| Word::new(n).unwrap());
        for (text, python, all) in [
            (r#"foo("Region.x", o)"#, 1, 0),
            (r#"df["Region.x"]"#, 1, 0),
            (r#"foo(expr('Region-id'))"#, 1, 0),
            (r#"df["Region-id"]"#, 0, 0),
            (r#"df[\"Region-id\"]"#, 0, 0),
            ("foo('`Region-id`')", 0, 0),
            (r#"foo("Region Name")"#, 0, 0),
        ] {
            assert_eq!(places(text, &word, &longer, true).len(), python, "{text}");
            assert_eq!(places(text, &word, &longer, false).len(), all, "{text}");
        }
    }

    #[test]
    fn odd_text_never_panics() {
        for text in [
            "\\",
            "\\u",
            "\\ud83d",
            "\\ud83d\\u0041",
            "%",
            "%f",
            "%f0%9f",
            "&#x;",
            "&;",
            "_x00",
            "é\\é%é_x_é",
            "]]]",
            "\"\"\"",
            "&#99999999999;",
        ] {
            places(text, &Word::new("region").unwrap(), &[], false);
            places(text, &Word::new("é").unwrap(), &[], false);
        }
        for text in [
            "",
            "{",
            "{\"a",
            "{\"a\":",
            "[[[",
            "{\"a\":[1,",
            "{]}",
            "\"\\",
            "{a:1}",
        ] {
            Spans::of(text);
        }
    }

    #[test]
    fn json_values_have_places() {
        let text = r#"{"a":[{"q":"x"},{"q":"yy"}],"b/c":1}"#;
        let s = Spans::of(text);
        let at = |p: &str| {
            let r = s.get(p).unwrap();
            &text[r.start as usize..r.end as usize]
        };
        assert_eq!(at("/a/1/q"), "\"yy\"");
        assert_eq!(at("/a/0"), "{\"q\":\"x\"}");
        assert_eq!(at("/b~1c"), "1");
        // A value inside a string is where the string is.
        assert_eq!(at("/a/0/q/deep"), "\"x\"");
    }
}
