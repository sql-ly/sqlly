//! Looks for original sensitive values in the finished copy.

use std::collections::{BTreeMap, HashMap, HashSet};

use sqlly_core::CellValue;

use super::engine::CopyEngine;
use super::mask::{MaskKey, each_field, plain_text, redact};
use super::schema::TableId;
use super::suggest::name_kind;
use super::write::has_mode;

/// Shorter values ("Al", "12") turn up everywhere by chance.
const MIN_EXACT: usize = 4;
const MIN_INSIDE: usize = 6;
/// Phone, tax and account numbers have at least nine digits. Shorter numbers
/// are ids and amounts, equal by chance.
const MIN_DIGITS: usize = 9;
/// Originals searched for inside longer text. Whole-cell comparison covers
/// every original.
const MAX_INSIDE: usize = 200_000;
const MAX_INSIDE_BYTES: usize = 400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeakFinding {
    pub table: String,
    pub column: String,
    /// Where the original value came from, as `table.column`.
    pub origin: String,
    pub cells: u64,
    /// Found inside a longer value, not as the whole value.
    pub inside: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LeakReport {
    pub findings: Vec<LeakFinding>,
    /// Original values remembered from the source.
    pub originals: u64,
    /// Masked values the check does not look for: short ones, small numbers,
    /// dates, amounts and binary data.
    pub not_compared: u64,
    /// Text cells read from the copy.
    pub cells_checked: u64,
    /// Cells equal to some original that masking also produced.
    pub coincidences: u64,
    /// Originals only compared with whole cells and not looked for inside
    /// longer text: short ones, short numbers, texts over 400 bytes, and
    /// those past the 200,000 that are held.
    pub whole_only: u64,
    /// Kept text that holds one word of a masked name. It can be an ordinary
    /// word, so it does not undo the copy.
    pub words: Vec<LeakFinding>,
}

/// Originals and generated values, kept as keyed hashes plus, for searching
/// inside text, the originals themselves. In memory only.
pub struct LeakWatch {
    key: MaskKey,
    origins: Vec<String>,
    exact: HashMap<[u8; 16], u32>,
    generated: HashSet<[u8; 16]>,
    /// By the first [`MIN_INSIDE`] bytes.
    inside: HashMap<[u8; MIN_INSIDE], Vec<(String, u32)>>,
    inside_count: usize,
    /// Columns that hold people's names, and the single words in them.
    name_origins: HashSet<u32>,
    words: HashMap<String, u32>,
    word_hits: Hits,
    report: LeakReport,
    findings: Hits,
}

/// Cells by table, column, origin and whether it was inside. Never a part of
/// the value itself: the result ends up in logs.
type Hits = BTreeMap<(String, String, u32, bool), u64>;

/// Texts and numbers of a document, with the field each is in.
fn leaves(value: &serde_json::Value, name: &str, found: &mut dyn FnMut(&str, &str)) {
    use serde_json::Value;
    match value {
        Value::String(text) => found(name, text),
        Value::Number(number) => found(name, &number.to_string()),
        Value::Array(items) => items.iter().for_each(|item| leaves(item, name, found)),
        Value::Object(fields) => fields
            .iter()
            .for_each(|(name, item)| leaves(item, name, found)),
        Value::Null | Value::Bool(_) => {}
    }
}

/// The digits of a number without a fraction, however the engine hands it
/// over and however long it is: phone and account numbers also live in decimal
/// and float columns. `None` for fractions and for anything else.
pub(super) fn whole_digits(value: &CellValue) -> Option<String> {
    let text = match value {
        CellValue::I64(number) => number.unsigned_abs().to_string(),
        CellValue::F64(number) if number.is_finite() && number.fract() == 0.0 => {
            format!("{:.0}", number.abs())
        }
        CellValue::String(text) => text.trim().trim_start_matches(['-', '+']).to_string(),
        _ => return None,
    };
    let (whole, rest) = text.split_once('.').unwrap_or((&text, ""));
    let plain = !whole.is_empty()
        && whole.bytes().all(|digit| digit.is_ascii_digit())
        && rest.bytes().all(|digit| digit == b'0');
    plain.then(|| whole.trim_start_matches('0').to_string())
}

/// As long as a phone, tax or account number.
pub(super) fn long_number(value: &CellValue) -> bool {
    whole_digits(value).is_some_and(|digits| digits.len() >= MIN_DIGITS)
}

/// Chinese, Japanese, Korean, Thai, Lao, Khmer and Burmese letters. Words in
/// these scripts are not, or not always, set apart by spaces.
fn runs_on(c: char) -> bool {
    matches!(c,
        '\u{e00}'..='\u{eff}'
        | '\u{1000}'..='\u{109f}'
        | '\u{1780}'..='\u{17ff}'
        | '\u{3005}'..='\u{3007}'
        | '\u{3040}'..='\u{30ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7af}'
        | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{3ffff}')
}

/// How much a text says: a name of two Chinese characters is as telling as a
/// Latin one of four letters.
fn weight(text: &str) -> usize {
    text.chars().map(|c| 1 + usize::from(runs_on(c))).sum()
}

/// Lowercase words long enough to mean something.
fn long_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| weight(word) >= MIN_EXACT && word.chars().any(char::is_alphabetic))
}

fn folded(value: &str) -> String {
    value.trim().to_lowercase()
}

/// The texts of a JSON document that spells letters as `\u00eb`.
fn unescaped(value: &CellValue) -> Option<String> {
    let CellValue::String(text) = value else {
        return None;
    };
    if !text.contains('\\') || !text.trim_start().starts_with(['{', '[']) {
        return None;
    }
    let document = serde_json::from_str(text).ok()?;
    let mut out = String::new();
    let mut add = |part: &str| {
        out.push_str(part);
        out.push('\n');
    };
    each_field(&document, &mut add);
    leaves(&document, "", &mut |_, leaf| add(leaf));
    Some(out.to_lowercase())
}

fn first_bytes(text: &str) -> Option<[u8; MIN_INSIDE]> {
    text.as_bytes().get(..MIN_INSIDE)?.try_into().ok()
}

/// A piece of code that can hold data.
#[derive(Debug, PartialEq, Eq)]
enum Literal {
    /// A string or a comment.
    Text(String),
    /// In double quotes, which hold a name or a string.
    Quoted(String),
    /// The digits of a long whole number.
    Number(String),
}

/// How deep a string can hold code with strings of its own.
const MAX_NESTED: u8 = 4;

/// The strings, comments and long numbers in code, by the engine's own rules.
/// Where a setting decides what a backslash does, both readings.
fn literals(engine: CopyEngine, mode: Option<&str>, code: &str) -> Vec<Literal> {
    let ansi = mode.is_some_and(|mode| has_mode(mode, "ANSI_QUOTES"));
    let readings: &[bool] = match engine {
        CopyEngine::MySql if code.contains('\\') => &[true, false],
        CopyEngine::MySql => &[true],
        CopyEngine::Postgres if code.contains("\\'") => &[false, true],
        _ => &[false],
    };
    let mut out = Vec::new();
    for backslash in readings {
        let reading = Reading {
            engine,
            backslash: *backslash,
            names: ansi || engine == CopyEngine::Postgres,
        };
        read_literals(reading, code, 0, &mut out);
    }
    out
}

#[derive(Clone, Copy)]
struct Reading {
    engine: CopyEngine,
    /// A backslash escapes what follows.
    backslash: bool,
    /// Double quotes hold names, never strings.
    names: bool,
}

fn read_literals(reading: Reading, code: &str, depth: u8, out: &mut Vec<Literal>) {
    let Reading {
        engine,
        backslash,
        names,
    } = reading;
    use CopyEngine::{MySql, Postgres, SqlServer, Sqlite};
    let in_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '@' | '#');
    let nested = |text: &str, out: &mut Vec<Literal>| {
        let code = text.contains(|c: char| matches!(c, '\'' | '"' | '$') || c.is_ascii_digit());
        if code && depth < MAX_NESTED {
            read_literals(reading, text, depth + 1, out);
        }
    };
    let mut rest = code;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        let next = after.chars().next();
        let line_comment = match c {
            '-' if next == Some('-') => {
                engine != MySql || after[1..].chars().next().is_none_or(char::is_whitespace)
            }
            '#' => engine == MySql,
            _ => false,
        };
        if line_comment {
            let (text, left) = rest.split_at(rest.find('\n').unwrap_or(rest.len()));
            let text = text.trim_start_matches(['-', '#']);
            nested(text, out);
            out.push(Literal::Text(text.to_string()));
            rest = left;
            continue;
        }
        match c {
            '/' if next == Some('*') => {
                let (text, left) =
                    block_comment(&after[1..], matches!(engine, Postgres | SqlServer));
                nested(text, out);
                out.push(Literal::Text(text.to_string()));
                rest = left;
            }
            '\'' => {
                let (text, left) = quoted(after, c, backslash);
                nested(&text, out);
                out.push(Literal::Text(text));
                rest = left;
            }
            '"' => {
                let (text, left) = quoted(after, c, backslash && engine == MySql && !names);
                if !names {
                    nested(&text, out);
                    out.push(Literal::Quoted(text));
                }
                rest = left;
            }
            '`' if matches!(engine, MySql | Sqlite) => rest = quoted(after, c, false).1,
            '[' if matches!(engine, SqlServer | Sqlite) => rest = quoted(after, ']', false).1,
            '$' if engine == Postgres => match dollar_quoted(rest) {
                Some((text, left)) => {
                    if depth < MAX_NESTED {
                        read_literals(reading, text, depth + 1, out);
                    }
                    // The outermost holds the code of a function.
                    if depth > 0 {
                        out.push(Literal::Text(text.to_string()));
                    }
                    rest = left;
                }
                None => rest = after,
            },
            _ if c.is_ascii_digit() || (c == '.' && next.is_some_and(|c| c.is_ascii_digit())) => {
                let end = number_end(rest);
                if let Some(digits) = number_digits(&rest[..end]) {
                    out.push(Literal::Number(digits));
                }
                // `0x1f` is no number.
                rest = rest[end..].trim_start_matches(in_name);
            }
            _ if in_name(c) => {
                let end = rest.find(|c| !in_name(c)).unwrap_or(rest.len());
                let (word, left) = rest.split_at(end);
                rest = left;
                if engine == Postgres
                    && word.eq_ignore_ascii_case("e")
                    && let Some(after) = left.strip_prefix('\'')
                {
                    let (text, left) = quoted(after, '\'', true);
                    nested(&text, out);
                    out.push(Literal::Text(text));
                    rest = left;
                }
            }
            _ => rest = after,
        }
    }
}

/// What a comment holds, and what comes after it.
fn block_comment(text: &str, nests: bool) -> (&str, &str) {
    let mut open = 1;
    let mut at = 0;
    while let Some(found) = text[at..].find(['*', '/']) {
        at += found;
        if text[at..].starts_with("*/") {
            open -= 1;
            if open == 0 {
                return (&text[..at], &text[at + 2..]);
            }
            at += 2;
        } else if nests && text[at..].starts_with("/*") {
            open += 1;
            at += 2;
        } else {
            at += 1;
        }
    }
    (text, "")
}

/// The value of a string whose first quote is gone, and what comes after it.
fn quoted(text: &str, quote: char, backslash: bool) -> (String, &str) {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c == quote {
            let Some(more) = rest.strip_prefix(quote) else {
                return (out, rest);
            };
            rest = more;
            out.push(c);
        } else if c == '\\' && backslash {
            let Some(c) = rest.chars().next() else { break };
            rest = &rest[c.len_utf8()..];
            let digits = match c {
                'x' => 2,
                'u' => 4,
                'U' => 8,
                _ => 0,
            };
            let code = rest.get(..digits).filter(|_| digits > 0);
            if let Some(code) = code
                && let Ok(number) = u32::from_str_radix(code, 16)
                && let Some(letter) = char::from_u32(number)
            {
                out.push(letter);
                rest = &rest[digits..];
                continue;
            }
            out.push(match c {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                c => c,
            });
        } else {
            out.push(c);
        }
    }
    (out, "")
}

/// What `$$` or `$tag$` at the start of `text` quotes, and what comes after it.
fn dollar_quoted(text: &str) -> Option<(&str, &str)> {
    let end = 1 + text[1..].find(|c: char| !c.is_alphanumeric() && c != '_')?;
    let tag = text.get(..=end).filter(|tag| tag.ends_with('$'))?;
    if tag[1..].starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let body = &text[tag.len()..];
    let close = body.find(tag)?;
    Some((&body[..close], &body[close + tag.len()..]))
}

/// Where the number at the start of `text` ends.
fn number_end(text: &str) -> usize {
    let digits = |from: usize| {
        text[from..]
            .find(|c: char| !c.is_ascii_digit() && c != '_')
            .map_or(text.len(), |end| from + end)
    };
    let mut end = digits(0);
    if text[end..].starts_with('.') {
        end = digits(end + 1);
    }
    if text[end..].starts_with(['e', 'E']) {
        let sign = usize::from(text[end + 1..].starts_with(['+', '-']));
        let exponent = digits(end + 1 + sign);
        if exponent > end + 1 + sign {
            end = exponent;
        }
    }
    end
}

/// The digits of a number in code, when it is whole and as long as those that
/// are looked for in rows. `5.551239999e+009` is one too.
fn number_digits(number: &str) -> Option<String> {
    let number = number.replace('_', "").to_ascii_lowercase();
    let (number, exponent) = number.split_once('e').unwrap_or((&number, "0"));
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let point = i64::try_from(whole.len()).ok()? + exponent.parse::<i64>().ok()?;
    let point = usize::try_from(point).ok().filter(|point| *point <= 60)?;
    let mut digits = format!("{whole}{fraction}");
    if digits.len() < point {
        digits.push_str(&"0".repeat(point - digits.len()));
    }
    let (whole, fraction) = digits.split_at(point);
    let whole = whole.trim_start_matches('0');
    (whole.len() >= MIN_DIGITS && fraction.bytes().all(|digit| digit == b'0'))
        .then(|| whole.to_string())
}

impl LeakWatch {
    pub fn new(key: &MaskKey) -> Self {
        Self {
            key: key.clone(),
            origins: Vec::new(),
            exact: HashMap::new(),
            generated: HashSet::new(),
            inside: HashMap::new(),
            inside_count: 0,
            name_origins: HashSet::new(),
            words: HashMap::new(),
            word_hits: BTreeMap::new(),
            report: LeakReport::default(),
            findings: BTreeMap::new(),
        }
    }

    pub fn origin(&mut self, table: &TableId, column: &str) -> u32 {
        self.origins.push(format!("{table}.{column}"));
        u32::try_from(self.origins.len() - 1).unwrap_or(u32::MAX)
    }

    /// Remembers a value that was masked away.
    pub fn original(&mut self, origin: u32, value: &CellValue) {
        if matches!(value, CellValue::Null) {
            return;
        }
        let text = match value {
            CellValue::I64(_) | CellValue::F64(_) if long_number(value) => {
                whole_digits(value).unwrap_or_default()
            }
            CellValue::I64(_) | CellValue::F64(_) => {
                self.report.not_compared += 1;
                return;
            }
            _ => folded(&plain_text(value)),
        };
        if self.name_origins.contains(&origin) {
            for word in long_words(&text) {
                if !self.words.contains_key(word) && self.words.len() < MAX_INSIDE {
                    self.words.insert(word.to_string(), origin);
                }
            }
        }
        if weight(&text) < MIN_EXACT {
            self.report.not_compared += 1;
            return;
        }
        if self.exact.contains_key(&self.key.remember(&text)) {
            return;
        }
        self.exact.insert(self.key.remember(&text), origin);
        self.report.originals += 1;
        // Bare numbers are part of too many other numbers to search for.
        let searchable = text.len() <= MAX_INSIDE_BYTES
            && (text.chars().any(char::is_alphabetic)
                || text.chars().filter(char::is_ascii_digit).count() >= 9);
        let start = first_bytes(&text).filter(|_| searchable && self.inside_count < MAX_INSIDE);
        let Some(start) = start else {
            self.report.whole_only += 1;
            return;
        };
        self.inside_count += 1;
        self.inside.entry(start).or_default().push((text, origin));
    }

    /// Remembers that a column holds names, whose words are looked for too.
    pub fn names(&mut self, origin: u32) {
        self.name_origins.insert(origin);
    }

    /// Counts a masked value nothing will be looked for.
    pub fn not_compared(&mut self, value: &CellValue) {
        if !matches!(value, CellValue::Null) {
            self.report.not_compared += 1;
        }
    }

    /// Remembers the personal-looking values inside a masked JSON document.
    /// Every other one (`"status": "active"`) would be found all over the copy.
    /// `hides` tells which field names are masked too.
    pub fn original_json(&mut self, origin: u32, value: &CellValue, hides: &dyn Fn(&str) -> bool) {
        let text = plain_text(value);
        let Ok(document) = serde_json::from_str(&text) else {
            self.original(origin, value);
            return;
        };
        // Field names can be data too: `{"jo@corp.com": …}`.
        each_field(&document, &mut |name| {
            if hides(name) {
                self.original(origin, &CellValue::String(name.into()));
            }
        });
        leaves(&document, "", &mut |name, leaf| {
            if name_kind(name).is_some() || redact(leaf) != leaf {
                self.original(origin, &CellValue::String(leaf.into()));
            } else {
                self.report.not_compared += 1;
            }
        });
    }

    pub fn generated_json(&mut self, value: &CellValue) {
        match serde_json::from_str(&plain_text(value)) {
            Ok(document) => {
                each_field(&document, &mut |name| {
                    self.generated(&CellValue::String(name.into()));
                });
                leaves(&document, "", &mut |_, leaf| {
                    self.generated(&CellValue::String(leaf.into()));
                });
            }
            Err(_) => self.generated(value),
        }
    }

    /// Remembers a value masking produced.
    pub fn generated(&mut self, value: &CellValue) {
        self.generated
            .insert(self.key.remember(&folded(&plain_text(value))));
    }

    /// Checks one cell of the copy. `masked` is whether the plan masks the
    /// column; there, a value masking produced proves nothing. `free` is
    /// whether text that people wrote is left in it.
    pub fn check(
        &mut self,
        table: &TableId,
        column: &str,
        masked: bool,
        free: bool,
        value: &CellValue,
    ) {
        let text = match value {
            CellValue::String(value) => folded(value),
            // Shorter numbers are ids and amounts, equal by chance.
            CellValue::I64(_) | CellValue::F64(_) if long_number(value) => {
                whole_digits(value).unwrap_or_default()
            }
            _ => return,
        };
        if weight(&text) < MIN_EXACT {
            return;
        }
        self.report.cells_checked += 1;
        let hash = self.key.remember(&text);
        if let Some(origin) = self.exact.get(&hash).copied() {
            if masked && self.generated.contains(&hash) {
                self.report.coincidences += 1;
            } else {
                self.found(table, column, origin, false);
            }
            return;
        }
        let hit = self
            .inside(&text, masked)
            .or_else(|| self.inside(&unescaped(value)?, masked))
            .or_else(|| self.inside_json(value, masked));
        if let Some(origin) = hit {
            self.found(table, column, origin, true);
            return;
        }
        if free && let Some(origin) = self.name_word(&text) {
            let place = (table.to_string(), column.to_string(), origin, true);
            *self.word_hits.entry(place).or_default() += 1;
        }
    }

    fn name_word(&self, text: &str) -> Option<u32> {
        if self.words.is_empty() {
            return None;
        }
        long_words(text).find_map(|word| self.words.get(word).copied())
    }

    /// A field name or value of a JSON document that is an original as a
    /// whole. Short ones are not searched for inside text.
    fn inside_json(&self, value: &CellValue, masked: bool) -> Option<u32> {
        let CellValue::String(text) = value else {
            return None;
        };
        if !text.trim_start().starts_with(['{', '[']) {
            return None;
        }
        let document = serde_json::from_str(text).ok()?;
        let mut hit = None;
        let mut look = |part: &str| {
            let part = folded(part);
            if hit.is_some() || weight(&part) < MIN_EXACT {
                return;
            }
            let hash = self.key.remember(&part);
            if let Some(origin) = self.exact.get(&hash)
                && !(masked && self.generated.contains(&hash))
            {
                hit = Some(*origin);
            }
        };
        each_field(&document, &mut look);
        leaves(&document, "", &mut |_, leaf| look(leaf));
        hit
    }

    /// Where the originals in a definition come from: those in its strings,
    /// numbers and comments, and single words of names there. `names` holds
    /// the names of its tables and columns, which are not data: they tell a
    /// name in double quotes from a string. `mode` is the one a MySQL routine
    /// or trigger has of its own.
    pub fn origins_in(
        &self,
        engine: CopyEngine,
        mode: Option<&str>,
        code: &str,
        names: &HashSet<String>,
    ) -> (Vec<String>, Vec<String>) {
        let (mut whole, mut words) = (Vec::new(), Vec::new());
        let known = |text: &str| self.exact.get(&self.key.remember(text)).copied();
        for literal in literals(engine, mode, code) {
            let text = match literal {
                Literal::Number(digits) => {
                    whole.extend(known(&digits));
                    continue;
                }
                Literal::Quoted(text) if names.contains(&text.to_lowercase()) => continue,
                Literal::Quoted(text) | Literal::Text(text) => folded(&text),
            };
            if let Some(origin) = known(&text).or_else(|| self.inside(&text, false)) {
                whole.push(origin);
            } else if let Some(origin) = self.name_word(&text) {
                words.push(origin);
            }
        }
        words.retain(|origin| !whole.contains(origin));
        let named = |mut origins: Vec<u32>| -> Vec<String> {
            origins.sort_unstable();
            origins.dedup();
            origins
                .into_iter()
                .filter_map(|origin| self.origins.get(origin as usize).cloned())
                .collect()
        };
        (named(whole), named(words))
    }

    /// The first original held inside `text`.
    fn inside(&self, text: &str, masked: bool) -> Option<u32> {
        if text.len() <= MIN_INSIDE || self.inside.is_empty() {
            return None;
        }
        let mut hit = None;
        for at in 0..=text.len() - MIN_INSIDE {
            let Some(start) = text
                .as_bytes()
                .get(at..at + MIN_INSIDE)
                .and_then(|bytes| <[u8; MIN_INSIDE]>::try_from(bytes).ok())
            else {
                break;
            };
            let Some(candidates) = self.inside.get(&start) else {
                continue;
            };
            hit = candidates
                .iter()
                .find(|(original, _)| {
                    text.as_bytes()[at..].starts_with(original.as_bytes())
                        && whole_words(text, at, original.len())
                        // `Anna Miller` drawn for somebody else, inside a
                        // longer masked value.
                        && !(masked
                            && self.generated.contains(&self.key.remember(original)))
                })
                .map(|(_, origin)| *origin);
            if hit.is_some() {
                break;
            }
        }
        hit
    }

    fn found(&mut self, table: &TableId, column: &str, origin: u32, inside: bool) {
        let entry = self
            .findings
            .entry((table.to_string(), column.to_string(), origin, inside))
            .or_default();
        *entry += 1;
    }

    pub fn finish(mut self) -> LeakReport {
        self.report.findings = listed(self.findings, &self.origins);
        self.report.words = listed(self.word_hits, &self.origins);
        self.report
    }
}

fn listed(hits: Hits, origins: &[String]) -> Vec<LeakFinding> {
    let mut found: Vec<LeakFinding> = hits
        .into_iter()
        .map(|((table, column, origin, inside), cells)| LeakFinding {
            table,
            column,
            origin: origins.get(origin as usize).cloned().unwrap_or_default(),
            cells,
            inside,
        })
        .collect();
    found.sort_by(|a, b| b.cells.cmp(&a.cells).then_with(|| a.table.cmp(&b.table)));
    found
}

/// Not in the middle of a longer word or number. In scripts that run words
/// together there is no such edge to look for.
fn whole_words(text: &str, at: usize, length: usize) -> bool {
    let end = at + length;
    let edge = |outside: Option<char>, inside: Option<char>| match (outside, inside) {
        (Some(outside), Some(inside)) => {
            !outside.is_alphanumeric() || runs_on(outside) || runs_on(inside)
        }
        _ => true,
    };
    let found = text.get(at..end).unwrap_or_default();
    edge(
        text.get(..at).and_then(|text| text.chars().next_back()),
        found.chars().next(),
    ) && edge(
        text.get(end..).and_then(|text| text.chars().next()),
        found.chars().next_back(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch() -> LeakWatch {
        LeakWatch::new(&MaskKey::new("a secret for the leak tests").expect("key"))
    }

    fn cell(value: &str) -> CellValue {
        CellValue::String(value.into())
    }

    #[test]
    fn whole_values_and_values_inside_text_are_found_but_not_shown() {
        let mut watch = watch();
        let customers = TableId::new("", "customers");
        let notes = TableId::new("", "notes");
        let origin = watch.origin(&customers, "email");
        watch.original(origin, &cell("Jo.Lee@corp.com"));
        watch.check(&notes, "author", false, false, &cell("jo.lee@CORP.com "));
        watch.check(
            &notes,
            "body",
            false,
            false,
            &cell("Mailed jo.lee@corp.com, no reply"),
        );
        watch.check(
            &notes,
            "body",
            false,
            false,
            &cell("Mailed xjo.lee@corp.community"),
        );
        let report = watch.finish();
        assert_eq!(report.findings.len(), 2);
        for finding in &report.findings {
            assert_eq!(finding.origin, "customers.email");
            assert_eq!(finding.cells, 1);
        }
    }

    #[test]
    fn a_name_the_lists_also_produce_is_a_coincidence_only_where_masked() {
        let mut watch = watch();
        let people = TableId::new("", "people");
        let origin = watch.origin(&people, "name");
        watch.original(origin, &cell("Anna Miller"));
        watch.generated(&cell("Anna Miller"));
        watch.check(&people, "name", true, false, &cell("Anna Miller"));
        watch.check(&people, "nickname", false, false, &cell("Anna Miller"));
        let report = watch.finish();
        assert_eq!(report.coincidences, 1);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].column, "nickname");
    }

    #[test]
    fn personal_values_inside_masked_json_are_looked_for() {
        let mut watch = watch();
        let t = TableId::new("", "t");
        let origin = watch.origin(&t, "profile");
        watch.original_json(
            origin,
            &cell(r#"{"contact": [{"email": "jo.lee@corp.com"}], "lastName": "Szymborska", "plan": "premium"}"#),
            &|_| false,
        );
        watch.generated_json(&cell(r#"{"plan": "qwertyu"}"#));
        watch.check(&t, "log", false, false, &cell("sent to jo.lee@corp.com"));
        watch.check(&t, "author", false, false, &cell("Szymborska"));
        watch.check(&t, "tier", false, false, &cell("premium"));
        let report = watch.finish();
        assert_eq!(report.originals, 2);
        assert_eq!(report.not_compared, 1);
        assert_eq!(report.findings.len(), 2);
    }

    #[test]
    fn values_nobody_looks_for_are_counted() {
        let mut watch = watch();
        let origin = watch.origin(&TableId::new("", "t"), "n");
        watch.original(origin, &CellValue::I64(42));
        watch.not_compared(&cell("1980-01-02"));
        watch.not_compared(&CellValue::Null);
        let report = watch.finish();
        assert_eq!((report.originals, report.not_compared), (0, 2));
    }

    #[test]
    fn short_values_and_text_outside_ascii_are_safe() {
        let mut watch = watch();
        let t = TableId::new("", "t");
        let origin = watch.origin(&t, "c");
        watch.original(origin, &cell("Al"));
        watch.original(origin, &cell("Žofie Müllerová"));
        watch.check(&t, "d", false, false, &cell("Al"));
        watch.check(&t, "d", false, false, &cell("ünicode Žofie Müllerová, ř"));
        let report = watch.finish();
        assert_eq!(report.not_compared, 1);
        assert_eq!(report.findings.len(), 1);
    }

    #[test]
    fn names_are_found_in_text_without_spaces() {
        let mut watch = watch();
        let t = TableId::new("", "t");
        let origin = watch.origin(&t, "name");
        for name in ["王小明", "山田太郎", "สมชาย ใจดี", "김민수"] {
            watch.original(origin, &cell(name));
        }
        for text in [
            "昨天王小明打电话来了",
            "本日山田太郎様より連絡",
            "คุณสมชาย ใจดีโทรมา",
            "어제 김민수가 전화했다",
        ] {
            watch.check(&t, "note", false, false, &cell(text));
        }
        let report = watch.finish();
        assert_eq!(report.not_compared, 0);
        assert_eq!(report.findings.iter().map(|f| f.cells).sum::<u64>(), 4);
    }

    #[test]
    fn one_word_of_a_name_is_mentioned_in_text_people_wrote() {
        let mut watch = watch();
        let t = TableId::new("", "t");
        let origin = watch.origin(&t, "name");
        watch.names(origin);
        watch.original(origin, &cell("Ana Lopez"));
        watch.check(&t, "note", false, true, &cell("Lopez called, ask Ana"));
        watch.check(&t, "code", false, false, &cell("lopez-17"));
        let report = watch.finish();
        assert!(report.findings.is_empty());
        assert_eq!(report.words.len(), 1);
        assert_eq!(report.words[0].column, "note");
    }

    #[test]
    fn numbers_of_any_length_are_followed() {
        let mut watch = watch();
        let t = TableId::new("", "t");
        let origin = watch.origin(&t, "account");
        let digits = "12345678901234567890123456";
        assert!(long_number(&cell(&format!("{digits}.00"))));
        assert!(long_number(&CellValue::F64(2.128675301e9)));
        assert!(!long_number(&cell("12345678.5")));
        assert!(!long_number(&CellValue::I64(-12_345_678)));
        watch.original(origin, &cell(digits));
        watch.check(&t, "note", false, false, &cell(&format!("acct {digits}")));
        assert_eq!(watch.finish().findings.len(), 1);
    }

    #[test]
    fn a_short_login_in_a_document_is_found() {
        let mut watch = watch();
        let t = TableId::new("", "t");
        let origin = watch.origin(&t, "prefs");
        watch.original_json(origin, &cell(r#"{"maria": 1, "theme": 2}"#), &|name| {
            name == "maria"
        });
        watch.check(&t, "old", false, false, &cell(r#"{"by": {"maria": true}}"#));
        watch.check(&t, "new", false, false, &cell(r#"{"theme": "dark"}"#));
        let report = watch.finish();
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].column, "old");
    }

    #[test]
    fn a_default_with_an_original_in_it_is_named() {
        let mut watch = watch();
        let origin = watch.origin(&TableId::new("", "people"), "rep");
        watch.names(origin);
        watch.original(origin, &cell("Mariazel Quintovic"));
        let none: [String; 0] = [];
        let default = "CREATE TABLE t (rep text DEFAULT 'Mariazel Quintovic')";
        assert_eq!(
            watch
                .origins_in(CopyEngine::Sqlite, None, default, &HashSet::new())
                .0,
            ["people.rep"]
        );
        let quoted = "CREATE VIEW v AS SELECT 1 /* don't, says Mariazel Quintovic */";
        assert_eq!(
            watch
                .origins_in(CopyEngine::Sqlite, None, quoted, &HashSet::new())
                .0,
            ["people.rep"]
        );
        // One word may be an ordinary one, and a column is not data.
        let list = "ALTER TABLE t ADD CHECK (rep IN ('Quintovic', 'Smith'))";
        assert_eq!(
            watch.origins_in(CopyEngine::Sqlite, None, list, &HashSet::new()),
            (vec![], vec!["people.rep".into()])
        );
        let column = "CREATE TABLE quintovic (mariazel text)";
        assert_eq!(
            watch
                .origins_in(CopyEngine::Sqlite, None, column, &HashSet::new())
                .1,
            none
        );
    }

    #[test]
    fn numbers_in_code_are_compared_like_those_in_rows() {
        for (number, digits) in [
            ("5551239999", Some("5551239999")),
            ("5551239999.", Some("5551239999")),
            ("0005551239999.000", Some("5551239999")),
            ("5.551239999000000e+009", Some("5551239999")),
            ("555123.9999E4", Some("5551239999")),
            ("5551239999000e-3", Some("5551239999")),
            ("5551239999.5", None),
            ("5.551239999e8", None),
            ("2024", None),
            ("1", None),
            ("1e999999999999", None),
            ("1e-999999999999", None),
        ] {
            assert_eq!(number_digits(number).as_deref(), digits, "{number}");
        }
        let mut watch = watch();
        let origin = watch.origin(&TableId::new("", "people"), "phone");
        watch.original(origin, &CellValue::I64(-5_551_239_999));
        watch.original(origin, &CellValue::I64(2024));
        for engine in [
            CopyEngine::SqlServer,
            CopyEngine::Postgres,
            CopyEngine::MySql,
            CopyEngine::Sqlite,
        ] {
            let found = |code| {
                watch
                    .origins_in(engine, None, code, &HashSet::new())
                    .0
                    .len()
            };
            for code in [
                "a <> -5551239999",
                "(a)=(5551239999.)",
                "a<5.551239999e+009",
                "(a)=N'5551239999'",
            ] {
                assert_eq!(found(code), 1, "{engine:?} {code}");
            }
            for code in [
                "a = 2024",
                "a = 15551239999",
                "a5551239999 = 1",
                "0x5551239999",
            ] {
                assert_eq!(found(code), 0, "{engine:?} {code}");
            }
        }
    }

    #[test]
    fn strings_are_read_as_each_engine_reads_them() {
        use CopyEngine::{MySql, Postgres, SqlServer, Sqlite};
        let mut watch = watch();
        let origin = watch.origin(&TableId::new("", "people"), "who");
        watch.original(origin, &cell("Oddfellow"));
        let names = HashSet::from(["oddfellow".to_string()]);
        let none = HashSet::new();
        for (engine, code, found) in [
            (MySql, r"d = 'it\'s' OR d = 'Oddfellow'", 1),
            (MySql, r"d = 'back\' OR d = 'Oddfellow'", 1),
            (MySql, r#"d = "it\"s" OR d = "Oddfellow""#, 1),
            (MySql, "5 --'x' OR d = 'Oddfellow'", 1),
            (MySql, "1 # it's\n OR d = 'Oddfellow'", 1),
            (MySql, "SELECT `Oddfellow` FROM t", 0),
            (SqlServer, r"d = 'C:\' OR d = N'Oddfellow'", 1),
            (
                SqlServer,
                r#"SET QUOTED_IDENTIFIER OFF; d = "Oddfellow""#,
                1,
            ),
            (SqlServer, "EXEC('SELECT 1 WHERE d = ''Oddfellow''')", 1),
            (SqlServer, "/* a /* it's */ b */ d = 'Oddfellow'", 1),
            (SqlServer, "SELECT [it's], 'Oddfellow'", 1),
            (SqlServer, "SELECT [Oddfellow] FROM t", 0),
            (Sqlite, r#"who TEXT DEFAULT "Oddfellow""#, 1),
            (Sqlite, "SELECT [it's], `it's`, 'Oddfellow'", 1),
            (Postgres, r"d = E'it\'s' OR d = 'Oddfellow'", 1),
            (
                Postgres,
                "AS $$ BEGIN x := 'it''s'; y := 'Oddfellow'; END $$",
                1,
            ),
            (Postgres, "AS $f$ SELECT $q$Oddfellow$q$ $f$", 1),
            (Postgres, "AS $f$ SELECT 1 FROM Oddfellow $f$", 0),
            (Postgres, r#"SELECT "Oddfellow" FROM t"#, 0),
        ] {
            let origins = watch.origins_in(engine, None, code, &none).0;
            assert_eq!(origins.len(), found, "{engine:?} {code}");
        }
        // A name of the schema is one.
        let column = r#"CREATE TABLE t ("Oddfellow" TEXT)"#;
        assert!(watch.origins_in(Sqlite, None, column, &names).0.is_empty());
        // Unfinished code stops at its end.
        for engine in [
            CopyEngine::SqlServer,
            CopyEngine::Postgres,
            CopyEngine::MySql,
            CopyEngine::Sqlite,
        ] {
            for code in [
                "'", "\"", "[", "`", "$", "$$", "$a$ 'x", "/*", "/* /*", "'\\", "1e", "1.", ".",
                "'é\\", "--",
            ] {
                let _ = watch.origins_in(engine, None, code, &none);
            }
        }
    }

    #[test]
    fn a_routine_is_read_under_its_own_mode() {
        let mut watch = watch();
        let origin = watch.origin(&TableId::new("", "people"), "who");
        watch.original(origin, &cell("Oddfellow"));
        for (mode, code, found) in [
            ("ANSI_QUOTES", r#"SELECT "Oddfellow" FROM t"#, 0),
            (
                "ANSI_QUOTES",
                r#"SELECT "it's" FROM t WHERE d = 'Oddfellow'"#,
                1,
            ),
            (
                "ANSI_QUOTES",
                r#"SELECT "a\" FROM t WHERE d = 'Oddfellow'"#,
                1,
            ),
            ("", r#"SELECT "Oddfellow""#, 1),
            ("NO_BACKSLASH_ESCAPES", r"SELECT 'C:\', 'Oddfellow'", 1),
            (
                "NO_BACKSLASH_ESCAPES",
                r"SELECT 'C:\' OR d = 'Oddfellow'",
                1,
            ),
        ] {
            let origins = watch
                .origins_in(CopyEngine::MySql, Some(mode), code, &HashSet::new())
                .0;
            assert_eq!(origins.len(), found, "{mode} {code}");
        }
    }
}
