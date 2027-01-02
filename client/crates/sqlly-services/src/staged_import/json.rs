//! JSON and JSON Lines, read as a stream with every number kept as written.
//!
//! `serde_json` would turn a 25-digit id or `1.10` into a float, so values are
//! taken as text here and typed later like any other cell.

use std::collections::HashMap;
use std::io::BufRead;

use serde::{Deserialize, Serialize};
use sqlly_core::DisplayMessage;
use tokio_util::sync::CancellationToken;

use super::{Cell, ImportError, Reason, say};

/// Deepest nesting inside one value.
const MAX_DEPTH: usize = 128;
/// Largest single value, so a broken file cannot fill memory.
const MAX_VALUE: usize = 64 * 1024 * 1024;

/// Column names in the order they first appear.
#[derive(Clone, Debug, Default)]
pub struct Columns {
    pub names: Vec<String>,
    /// Set it to be told about lists that are not read. That takes reading a
    /// JSON file to its end.
    pub lists: Option<Lists>,
    index: HashMap<String, usize>,
}

impl Columns {
    /// `told`: whether to name lists that are not read.
    pub fn new(told: bool) -> Self {
        Self {
            lists: told.then(Lists::default),
            ..Self::default()
        }
    }

    /// Where `name` is, added at the end when it is new.
    pub fn position(&mut self, name: &str) -> usize {
        if let Some(at) = self.index.get(name) {
            return *at;
        }
        self.names.push(name.to_string());
        self.index.insert(name.to_string(), self.names.len() - 1);
        self.names.len() - 1
    }
}

/// The lists of an object such as `{"data": [...], "errors": [...]}`. Only the
/// first gives rows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lists {
    pub read: String,
    /// The others that are not empty.
    pub left_out: Vec<String>,
}

impl Lists {
    /// `None` when nothing is left out.
    pub fn message(&self) -> Option<DisplayMessage> {
        (!self.left_out.is_empty()).then(|| {
            say(
                "workbench.staged_import.evidence.json_lists",
                "The file holds more than one list. Only {name} is read. Not loaded: {others}.",
                &[("name", &self.read), ("others", &self.left_out.join(", "))],
            )
        })
    }
}

/// The JSON text of a value, or nothing when the value is only passed over.
struct Raw {
    bytes: Vec<u8>,
    keep: bool,
}

impl Raw {
    fn new(keep: bool) -> Self {
        Self {
            bytes: Vec::new(),
            keep,
        }
    }

    fn add(&mut self, bytes: &[u8]) {
        if self.keep {
            self.bytes.extend_from_slice(bytes);
        }
    }
}

pub struct Scanner<R> {
    input: R,
    /// Stops a long value too, not only the next row.
    pub cancel: Option<CancellationToken>,
    peeked: Option<u8>,
    pub line: u64,
}

type Scan<T> = Result<T, ImportError>;

impl<R: BufRead> Scanner<R> {
    pub fn new(input: R) -> Self {
        Self {
            input,
            cancel: None,
            peeked: None,
            line: 1,
        }
    }

    fn peek(&mut self) -> Scan<Option<u8>> {
        if self.peeked.is_none() {
            let buffer = self.input.fill_buf()?;
            if let Some(byte) = buffer.first().copied() {
                self.input.consume(1);
                self.peeked = Some(byte);
            }
        }
        Ok(self.peeked)
    }

    fn bump(&mut self) -> Scan<Option<u8>> {
        let byte = self.peek()?;
        self.peeked = None;
        if byte == Some(b'\n') {
            self.line += 1;
        }
        Ok(byte)
    }

    /// The next byte that is not white space, still unread.
    pub fn next_token(&mut self) -> Scan<Option<u8>> {
        while let Some(byte) = self.peek()? {
            if !matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
                return Ok(Some(byte));
            }
            self.bump()?;
        }
        Ok(None)
    }

    fn broken(&self, what: &str) -> ImportError {
        ImportError(say(
            "workbench.staged_import.error.json_broken",
            "The JSON breaks on line {line}: {detail}. Nothing was loaded.",
            &[("line", &self.line), ("detail", &what)],
        ))
    }

    fn expect(&mut self, want: u8) -> Scan<()> {
        match self.next_token()? {
            Some(byte) if byte == want => {
                self.bump()?;
                Ok(())
            }
            Some(byte) => Err(self.broken(&format!(
                "expected {} but found {}",
                char::from(want),
                char::from(byte).escape_default()
            ))),
            None => Err(self.broken("the file ends too early")),
        }
    }

    fn string(&mut self) -> Scan<String> {
        self.expect(b'"')?;
        let mut bytes = Vec::new();
        loop {
            match self.bump()? {
                None => return Err(self.broken("a string never ends")),
                Some(b'"') => break,
                Some(b'\\') => self.escape(&mut bytes)?,
                Some(byte) => bytes.push(byte),
            }
            if bytes.len() > MAX_VALUE {
                return Err(self.broken("a value is larger than 64 MB"));
            }
        }
        String::from_utf8(bytes).map_err(|_| self.broken("a string is not UTF-8"))
    }

    fn escape(&mut self, out: &mut Vec<u8>) -> Scan<()> {
        let plain = match self.bump()? {
            Some(b'"') => b'"',
            Some(b'\\') => b'\\',
            Some(b'/') => b'/',
            Some(b'b') => 8,
            Some(b'f') => 12,
            Some(b'n') => b'\n',
            Some(b'r') => b'\r',
            Some(b't') => b'\t',
            Some(b'u') => {
                let first = self.hex()?;
                let code = if (0xD800..0xDC00).contains(&first) {
                    if self.bump()? != Some(b'\\') || self.bump()? != Some(b'u') {
                        return Err(self.broken("half of a \\u pair is missing"));
                    }
                    let second = self.hex()?;
                    if !(0xDC00..0xE000).contains(&second) {
                        return Err(self.broken("half of a \\u pair is missing"));
                    }
                    0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                } else {
                    first
                };
                let c = char::from_u32(code)
                    .ok_or_else(|| self.broken("half of a \\u pair is missing"))?;
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                return Ok(());
            }
            _ => return Err(self.broken("unknown escape in a string")),
        };
        out.push(plain);
        Ok(())
    }

    fn hex(&mut self) -> Scan<u32> {
        let mut code = 0;
        for _ in 0..4 {
            let digit = self
                .bump()?
                .and_then(|b| char::from(b).to_digit(16))
                .ok_or_else(|| self.broken("bad \\u escape"))?;
            code = code * 16 + digit;
        }
        Ok(code)
    }

    /// One value as a cell. Lists and objects keep their JSON text.
    fn value(&mut self) -> Scan<Cell> {
        match self.next_token()? {
            Some(b'"') => Ok(Cell::Quoted(self.string()?)),
            Some(b'{' | b'[') => {
                let mut raw = Raw::new(true);
                self.nested(&mut raw, 0)?;
                String::from_utf8(raw.bytes)
                    .map(Cell::Quoted)
                    .map_err(|_| self.broken("a string is not UTF-8"))
            }
            Some(_) => {
                let word = self.word()?;
                match word.as_str() {
                    "null" => Ok(Cell::Null),
                    "true" | "false" => Ok(Cell::Text(word)),
                    _ if is_number(&word) => Ok(Cell::Text(word)),
                    _ => Err(self.broken(&format!("unexpected {}", word.escape_default()))),
                }
            }
            None => Err(self.broken("the file ends too early")),
        }
    }

    fn word(&mut self) -> Scan<String> {
        let mut word = String::new();
        while let Some(byte) = self.peek()? {
            if matches!(
                byte,
                b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b':'
            ) || word.len() > 4096
            {
                break;
            }
            word.push(char::from(byte));
            self.bump()?;
        }
        Ok(word)
    }

    /// Copy a list or object, checked for structure. Whether it holds
    /// anything.
    fn nested(&mut self, raw: &mut Raw, depth: usize) -> Scan<bool> {
        if self.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(ImportError::cancelled());
        }
        if depth > MAX_DEPTH {
            return Err(self.broken("lists and objects are nested too deeply"));
        }
        if raw.bytes.len() > MAX_VALUE {
            return Err(self.broken("a value is larger than 64 MB"));
        }
        let Some(open) = self.next_token()? else {
            return Err(self.broken("the file ends too early"));
        };
        let close = match open {
            b'{' => b'}',
            b'[' => b']',
            b'"' => {
                let text = self.string()?;
                raw.add(&serde_json::to_vec(&text)?);
                return Ok(true);
            }
            _ => {
                let word = self.word()?;
                if !(is_number(&word) || matches!(word.as_str(), "true" | "false" | "null")) {
                    return Err(self.broken(&format!("unexpected {}", word.escape_default())));
                }
                raw.add(word.as_bytes());
                return Ok(true);
            }
        };
        self.bump()?;
        raw.add(&[open]);
        let mut first = true;
        loop {
            if self.next_token()? == Some(close) && first {
                self.bump()?;
                break;
            }
            if open == b'{' {
                let key = self.string()?;
                raw.add(&serde_json::to_vec(&key)?);
                self.expect(b':')?;
                raw.add(b":");
            }
            self.nested(raw, depth + 1)?;
            first = false;
            match self.next_token()? {
                Some(b',') => {
                    self.bump()?;
                    raw.add(b",");
                }
                Some(byte) if byte == close => {
                    self.bump()?;
                    break;
                }
                _ => return Err(self.broken("a comma or closing bracket is missing")),
            }
        }
        raw.add(&[close]);
        Ok(!first)
    }

    /// One item of the table. An object gives one cell per column known so
    /// far; anything else is kept as text and set aside.
    fn item(&mut self, columns: &mut Columns) -> Scan<(Vec<Cell>, Option<Reason>)> {
        if self.next_token()? != Some(b'{') {
            let cell = self.value()?;
            return Ok((vec![cell], Some(Reason::NotAnObject)));
        }
        self.bump()?;
        let mut cells = vec![Cell::Absent; columns.names.len()];
        let mut fault = None;
        let mut first = true;
        loop {
            if self.next_token()? == Some(b'}') && first {
                self.bump()?;
                break;
            }
            first = false;
            let key = self.string()?;
            self.expect(b':')?;
            let value = self.value()?;
            let at = columns.position(&key);
            if at >= cells.len() {
                cells.resize(at + 1, Cell::Absent);
            }
            if cells[at] != Cell::Absent {
                fault = Some(Reason::NotJson {
                    detail: format!("the key {key} is there twice"),
                });
            }
            cells[at] = value;
            match self.next_token()? {
                Some(b',') => {
                    self.bump()?;
                }
                Some(b'}') => {
                    self.bump()?;
                    break;
                }
                _ => return Err(self.broken("a comma or closing brace is missing")),
            }
        }
        Ok((cells, fault))
    }

    /// Read a list of objects, or the first list inside an object such as
    /// `{"data": [...]}`. `row` gets the line each item starts on. With
    /// `columns.lists` set, the file is read to its end and the other lists
    /// are named there.
    pub fn table(
        &mut self,
        columns: &mut Columns,
        row: &mut dyn FnMut(u64, Vec<Cell>, Option<Reason>) -> Result<(), ImportError>,
    ) -> Scan<()> {
        let bare = self.next_token()? == Some(b'[');
        let mut name = String::new();
        match self.next_token()? {
            Some(b'[') => {}
            Some(b'{') => {
                self.bump()?;
                loop {
                    if self.next_token()? == Some(b'}') {
                        return Err(no_list());
                    }
                    name = self.string()?;
                    self.expect(b':')?;
                    if self.next_token()? == Some(b'[') {
                        break;
                    }
                    self.nested(&mut Raw::new(false), 0)?;
                    if self.next_token()? == Some(b',') {
                        self.bump()?;
                    }
                }
            }
            _ => return Err(no_list()),
        }
        self.expect(b'[')?;
        if self.next_token()? == Some(b']') {
            return self.end_of_list(bare, name, columns);
        }
        loop {
            self.next_token()?;
            let line = self.line;
            let (cells, fault) = self.item(columns)?;
            row(line, cells, fault)?;
            match self.next_token()? {
                Some(b',') => {
                    self.bump()?;
                }
                Some(b']') => return self.end_of_list(bare, name, columns),
                _ => return Err(self.broken("a comma or closing bracket is missing")),
            }
        }
    }

    /// Nothing may follow a list that is the whole file: a second list would
    /// be lost without a word. In an object the other lists are named.
    fn end_of_list(&mut self, bare: bool, name: String, columns: &mut Columns) -> Scan<()> {
        self.bump()?;
        if !bare {
            let Some(lists) = &mut columns.lists else {
                return Ok(());
            };
            lists.read = name;
            self.rest_of_object(&mut lists.left_out)?;
        }
        if self.next_token()?.is_some() {
            return Err(self.broken(if bare {
                "there is more after the list"
            } else {
                "there is more after the object"
            }));
        }
        Ok(())
    }

    /// Up to the closing brace, noting every list that is not empty.
    fn rest_of_object(&mut self, lists: &mut Vec<String>) -> Scan<()> {
        loop {
            match self.next_token()? {
                Some(b',') => {
                    self.bump()?;
                }
                Some(b'}') => {
                    self.bump()?;
                    return Ok(());
                }
                _ => return Err(self.broken("a comma or closing brace is missing")),
            }
            let name = self.string()?;
            self.expect(b':')?;
            let is_list = self.next_token()? == Some(b'[');
            let holds = self.nested(&mut Raw::new(false), 0)?;
            if is_list && holds {
                lists.push(name);
            }
        }
    }
}

fn no_list() -> ImportError {
    ImportError(say(
        "workbench.staged_import.error.json_no_list",
        "The JSON holds no list of objects to read as rows.",
        &[],
    ))
}

/// The JSON grammar's number: no leading zeros, no bare point.
fn is_number(word: &str) -> bool {
    let rest = word.strip_prefix('-').unwrap_or(word);
    let (mantissa, exponent) = match rest.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (rest, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(whole)
        && (whole == "0" || !whole.starts_with('0'))
        && fraction.is_none_or(digits)
        && exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)))
}

/// One line of JSON Lines.
pub fn read_line(text: &str, columns: &mut Columns) -> (Vec<Cell>, Option<Reason>) {
    let mut scanner = Scanner::new(text.as_bytes());
    let result = scanner.item(columns).and_then(|item| {
        if scanner.next_token()?.is_some() {
            return Err(scanner.broken("there is more after the object"));
        }
        Ok(item)
    });
    result.unwrap_or_else(|error| {
        let detail = error
            .0
            .arguments()
            .find(|(name, _)| *name == "detail")
            .map_or_else(|| error.to_string(), |(_, value)| value.to_string());
        (
            vec![Cell::Text(text.to_string())],
            Some(Reason::NotJson { detail }),
        )
    })
}

/// Whether text that starts with `{` holds one object per line. A single
/// object that wraps a list, such as `{"data": [{...}]}`, does not.
pub fn looks_like_lines(sample: &str) -> bool {
    let mut lines = sample.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines.next().filter(|l| l.trim_start().starts_with('{')) else {
        return false;
    };
    let Ok(object) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(first)
    else {
        return false;
    };
    match lines.next() {
        Some(second) => second.trim_start().starts_with('{'),
        None => !object.values().any(|value| {
            value
                .as_array()
                .and_then(|items| items.first())
                .is_some_and(serde_json::Value::is_object)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Rows = Vec<(u64, Vec<Cell>, Option<Reason>)>;

    fn read(text: &str) -> Result<(Vec<String>, Rows), ImportError> {
        let mut columns = Columns::default();
        let mut rows = Vec::new();
        Scanner::new(text.as_bytes()).table(&mut columns, &mut |line, cells, fault| {
            rows.push((line, cells, fault));
            Ok(())
        })?;
        Ok((columns.names, rows))
    }

    #[test]
    fn numbers_keep_their_text_and_null_is_not_empty() {
        let (names, rows) = read(
            "[{\"id\": 12345678901234567890123, \"p\": 1.10, \"s\": \"\", \"n\": null},\n {\"new\": true}]",
        )
        .unwrap();
        assert_eq!(names, ["id", "p", "s", "n", "new"]);
        assert_eq!(
            rows[0].1,
            [
                Cell::Text("12345678901234567890123".into()),
                Cell::Text("1.10".into()),
                Cell::Quoted(String::new()),
                Cell::Null
            ]
        );
        assert_eq!(rows[1].0, 2);
        assert_eq!(rows[1].1[0], Cell::Absent);
        assert_eq!(rows[1].1[4], Cell::Text("true".into()));
    }

    #[test]
    fn wrapped_lists_escapes_and_nested_values() {
        let (_, rows) = read(
            r#"{"count": 1, "meta": {"a": [1, 2]}, "data": [{"t": "\u00e9\ud83d\ude42\n", "o": {"k": [1, "x\"y"]}, "e": []}]}"#,
        )
        .unwrap();
        assert_eq!(rows[0].1[0], Cell::Quoted("é🙂\n".into()));
        assert_eq!(rows[0].1[1], Cell::Quoted(r#"{"k":[1,"x\"y"]}"#.into()));
        assert_eq!(rows[0].1[2], Cell::Quoted("[]".into()));
    }

    fn lists(text: &str) -> Result<Lists, ImportError> {
        let mut columns = Columns::new(true);
        Scanner::new(text.as_bytes()).table(&mut columns, &mut |_, _, _| Ok(()))?;
        Ok(columns.lists.unwrap())
    }

    #[test]
    fn lists_that_are_not_read_are_named() {
        let found = lists(
            r#"{"n": 1, "users": [], "orders": [{"id": 1}], "more": {"deep": [1]}, "none": [], "tags": ["a"]}"#,
        )
        .unwrap();
        assert_eq!(found.read, "users");
        assert_eq!(found.left_out, ["orders", "tags"]);
        let said = found.message().unwrap().to_string();
        assert!(said.contains("Only users is read"), "{said}");
        assert!(said.contains("orders, tags"), "{said}");
        let one = lists(r#"{"data": [{"a": 1}], "next": null}"#).unwrap();
        assert_eq!(one.message(), None);
        assert_eq!(lists("[{\"a\": 1}]").unwrap().message(), None);
    }

    #[test]
    fn a_file_cut_off_after_its_list_is_broken() {
        for cut in [
            r#"{"data": [{"a": 1}], "next": "#,
            r#"{"data": [{"a": 1}]"#,
            r#"{"data": [{"a": 1}]} {}"#,
        ] {
            assert!(lists(cut).is_err(), "{cut}");
        }
    }

    #[test]
    fn an_item_that_is_not_an_object_is_set_aside() {
        let (_, rows) = read("[{\"a\": 1}, 7, {\"a\": 2}]").unwrap();
        assert_eq!(rows[1].2, Some(Reason::NotAnObject));
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn a_key_that_is_there_twice_sets_the_row_aside() {
        let (_, rows) = read("[{\"a\": 1, \"a\": 2}, {\"a\": null}]").unwrap();
        assert!(matches!(rows[0].2, Some(Reason::NotJson { .. })));
        assert_eq!(rows[1].2, None);
        let mut columns = Columns::default();
        assert!(
            read_line("{\"a\": null, \"a\": 2}", &mut columns)
                .1
                .is_some()
        );
    }

    #[test]
    fn a_second_list_is_not_lost_without_a_word() {
        assert!(read("[{\"a\": 1}]\n[{\"a\": 2}]").is_err());
        assert!(read("[] [{\"a\": 2}]").is_err());
        assert!(read("[{\"a\": 1}]\n").is_ok());
    }

    #[test]
    fn broken_json_names_the_line() {
        let error = read("[{\"a\": 1},\n {\"a\" 2}]").unwrap_err();
        assert!(error.to_string().contains("line 2"), "{error}");
        assert!(read("[{\"a\": 01}]").is_err());
        assert!(read("[{\"a\": 1,}]").is_err());
        assert!(read("[1, 2").is_err());
        assert!(read("\"x\"").is_err());
    }

    #[test]
    fn a_bad_line_costs_one_row() {
        let mut columns = Columns::default();
        assert_eq!(read_line("{\"a\": 1}", &mut columns).1, None);
        for bad in ["{\"a\": 1", "{\"a\": 1} x"] {
            let (cells, fault) = read_line(bad, &mut columns);
            assert!(matches!(fault, Some(Reason::NotJson { .. })), "{bad}");
            assert_eq!(cells, [Cell::Text(bad.into())]);
        }
    }

    #[test]
    fn tells_lines_from_one_object() {
        assert!(looks_like_lines("{\"a\":1}\n{\"a\":2}\n"));
        assert!(!looks_like_lines("{\n\"data\": []}"));
        assert!(!looks_like_lines("[{\"a\":1}]"));
        assert!(!looks_like_lines("{\"data\":[{\"a\":1}]}"));
        assert!(looks_like_lines("{\"tags\":[1,2]}"));
    }
}
