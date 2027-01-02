//! CSV, TSV and their relatives, read as a stream.
//!
//! The unit is a line of bytes: each is decoded on its own, so a file that
//! mixes encodings spoils only the rows that are wrong. A quoted value may
//! span lines. When a quote never closes, only the line it opens on is set
//! aside, and reading goes on from the next line.

use std::collections::VecDeque;
use std::io::{BufRead, Read};

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use sqlly_core::DisplayMessage;

use super::encoding::fallback;
use super::values::{DateText, NumberStyle, decimal};
use super::{Cell, ImportError, Reason, say, say_about};

/// Longest line. A file with no line breaks is not a text table.
const MAX_LINE: u64 = 64 * 1024 * 1024;
/// How far to look for a closing quote before calling it unclosed.
const QUOTE_REACH: usize = 8 * 1024 * 1024;
/// The reach once a file has shown many unclosed quotes, so that a file full
/// of inch marks does not read its tail over and over.
const SHORT_QUOTE_REACH: usize = 64 * 1024;
const MANY_OPEN_QUOTES: u32 = 50;

pub const DELIMITERS: [char; 5] = [',', ';', '\t', '|', '\u{1f}'];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// 1-based line of the file the record starts on.
    pub line: u64,
    pub cells: Vec<Cell>,
    pub fault: Option<Reason>,
}

#[derive(Clone, Debug)]
pub(super) struct Line {
    pub number: u64,
    pub text: String,
    /// The line break, kept because it may be part of a quoted value.
    end: &'static str,
    pub fault: Option<Reason>,
}

/// Splits bytes into decoded lines.
pub(super) struct Lines<R> {
    input: R,
    encoding: &'static Encoding,
    /// Lines end in a lone carriage return (old Mac files).
    cr_only: bool,
    number: u64,
}

impl<R: BufRead> Lines<R> {
    pub fn new(input: R, encoding: &'static Encoding, cr_only: bool) -> Self {
        Self {
            input,
            encoding,
            cr_only,
            number: 0,
        }
    }

    pub fn next(&mut self) -> Result<Option<Line>, ImportError> {
        let mut bytes = Vec::new();
        let mark = if self.cr_only { b'\r' } else { b'\n' };
        loop {
            let room = MAX_LINE.saturating_sub(bytes.len() as u64);
            let read = (&mut self.input).take(room).read_until(mark, &mut bytes)?;
            if bytes.len() as u64 >= MAX_LINE {
                return Err(ImportError(say(
                    "workbench.staged_import.error.line_too_long",
                    "Line {line} is longer than 64 MB. This does not look like a text table.",
                    &[("line", &(self.number + 1))],
                )));
            }
            if read == 0 || bytes.last() != Some(&mark) {
                break;
            }
            // In UTF-16 the mark is a pair of bytes at an even position.
            let at = bytes.len() - 1;
            if self.encoding == UTF_16LE {
                if at % 2 == 1 {
                    continue;
                }
                let mut high = [0u8; 1];
                if self.input.read(&mut high)? == 0 {
                    break;
                }
                bytes.push(high[0]);
                if high[0] != 0 {
                    continue;
                }
            } else if self.encoding == UTF_16BE && (at % 2 == 0 || bytes[at - 1] != 0) {
                continue;
            }
            break;
        }
        if bytes.is_empty() {
            return Ok(None);
        }
        self.number += 1;
        let (mut text, fault) = self.decode(&bytes);
        let end = if text.ends_with("\r\n") {
            "\r\n"
        } else if text.ends_with('\n') {
            "\n"
        } else if self.cr_only && text.ends_with('\r') {
            "\r"
        } else {
            ""
        };
        text.truncate(text.len() - end.len());
        Ok(Some(Line {
            number: self.number,
            text,
            end,
            fault,
        }))
    }

    fn decode(&self, bytes: &[u8]) -> (String, Option<Reason>) {
        let (text, lossy) = self.encoding.decode_without_bom_handling(bytes);
        if !lossy {
            return (text.into_owned(), None);
        }
        if self.encoding == UTF_8 {
            let (text, _) = fallback().decode_without_bom_handling(bytes);
            return (
                text.into_owned(),
                Some(Reason::Encoding {
                    encoding: UTF_8.name().to_string(),
                    read_as: fallback().name().to_string(),
                }),
            );
        }
        (
            text.into_owned(),
            Some(Reason::LostCharacters {
                encoding: self.encoding.name().to_string(),
            }),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum At {
    Start,
    Bare,
    Quoted,
    AfterQuote,
}

/// Splits one record, fed line by line.
struct Splitter {
    delimiter: char,
    cells: Vec<Cell>,
    field: String,
    at: At,
    was_quoted: bool,
    /// Spaces since the closing quote.
    gap: usize,
    stray: bool,
}

impl Splitter {
    fn new(delimiter: char) -> Self {
        Self {
            delimiter,
            cells: Vec::new(),
            field: String::new(),
            at: At::Start,
            was_quoted: false,
            gap: 0,
            stray: false,
        }
    }

    fn close_field(&mut self) {
        let field = std::mem::take(&mut self.field);
        self.cells.push(if self.was_quoted {
            Cell::Quoted(field)
        } else {
            Cell::Text(field)
        });
        self.was_quoted = false;
        self.gap = 0;
        self.at = At::Start;
    }

    /// Take one line. True when the record is complete.
    fn feed(&mut self, line: &str) -> bool {
        for (i, c) in line.char_indices() {
            match self.at {
                At::Quoted => {
                    if c == '"' {
                        self.at = At::AfterQuote;
                    } else {
                        self.field.push(c);
                    }
                }
                At::AfterQuote if c == '"' && self.gap == 0 => {
                    self.field.push('"');
                    self.at = At::Quoted;
                }
                _ if c == self.delimiter => self.close_field(),
                At::Start if c == '"' => {
                    self.was_quoted = true;
                    self.at = At::Quoted;
                }
                // `a, "b, c"`: a space before the quote is not a value.
                At::Start if c == ' ' && line[i..].trim_start_matches(' ').starts_with('"') => {}
                At::Start => {
                    self.field.push(c);
                    self.at = At::Bare;
                }
                At::Bare => self.field.push(c),
                At::AfterQuote if c == ' ' => self.gap += 1,
                // The row is set aside, so a later quote here opens nothing
                // that could take the next lines with it.
                At::AfterQuote => {
                    self.stray = true;
                    self.field.extend(std::iter::repeat_n(' ', self.gap));
                    self.field.push(c);
                    self.at = At::Bare;
                }
            }
        }
        if self.at == At::Quoted {
            return false;
        }
        self.close_field();
        true
    }
}

pub struct Reader<R> {
    lines: Lines<R>,
    delimiter: char,
    /// Lines read ahead and given back.
    pending: VecDeque<Line>,
    open_quotes: u32,
    /// Lines with nothing on them. They are not rows.
    pub blank_lines: u64,
}

impl<R: BufRead> Reader<R> {
    /// `input` starts after any byte order mark.
    pub fn new(input: R, encoding: &'static Encoding, delimiter: char, cr_only: bool) -> Self {
        Self {
            lines: Lines::new(input, encoding, cr_only),
            delimiter,
            pending: VecDeque::new(),
            open_quotes: 0,
            blank_lines: 0,
        }
    }

    fn next_line(&mut self) -> Result<Option<Line>, ImportError> {
        match self.pending.pop_front() {
            Some(line) => Ok(Some(line)),
            None => self.lines.next(),
        }
    }

    /// Pass over `count` lines as they are, without looking at quotes.
    pub fn skip_lines(&mut self, count: u32) -> Result<(), ImportError> {
        for _ in 0..count {
            if self.next_line()?.is_none() {
                break;
            }
        }
        Ok(())
    }

    pub fn next_record(&mut self) -> Result<Option<Record>, ImportError> {
        let first = loop {
            match self.next_line()? {
                None => return Ok(None),
                // Delimiters alone are a row of empty values, tabs included.
                Some(line)
                    if line.text.trim().is_empty() && !line.text.contains(self.delimiter) =>
                {
                    self.blank_lines += 1;
                }
                Some(line) => break line,
            }
        };
        let reach = if self.open_quotes >= MANY_OPEN_QUOTES {
            SHORT_QUOTE_REACH
        } else {
            QUOTE_REACH
        };
        let mut splitter = Splitter::new(self.delimiter);
        let mut fault = first.fault.clone();
        let mut ahead: Vec<Line> = Vec::new();
        let mut held = first.text.len();
        let mut done = splitter.feed(&first.text);
        while !done {
            splitter
                .field
                .push_str(ahead.last().map_or(first.end, |line| line.end));
            let next = if held > reach {
                None
            } else {
                self.next_line()?
            };
            let Some(line) = next else {
                self.open_quotes += 1;
                for line in ahead.into_iter().rev() {
                    self.pending.push_front(line);
                }
                return Ok(Some(Record {
                    line: first.number,
                    cells: vec![Cell::Text(first.text)],
                    fault: Some(Reason::OpenQuote),
                }));
            };
            held += line.text.len();
            done = splitter.feed(&line.text);
            if fault.is_none() {
                fault.clone_from(&line.fault);
            }
            ahead.push(line);
        }
        if splitter.stray && fault.is_none() {
            fault = Some(Reason::TextAfterQuote);
        }
        Ok(Some(Record {
            line: first.number,
            cells: splitter.cells,
            fault,
        }))
    }
}

/// Make `record` as wide as the file. Extra empty values hold nothing and are
/// dropped; anything else that does not fit is a fault.
pub fn fit(record: &mut Record, width: usize) {
    if record.fault.is_some() {
        return;
    }
    let have = record.cells.len();
    if have > width {
        let extra_is_empty = record.cells[width..]
            .iter()
            .all(|cell| cell.shown().is_none_or(str::is_empty));
        if extra_is_empty {
            record.cells.truncate(width);
        } else {
            record.fault = Some(Reason::TooMany { have, want: width });
        }
    } else if have < width {
        record.fault = Some(Reason::TooFew { have, want: width });
    }
}

/// The layout of a delimited file, with why.
#[derive(Clone, Debug)]
pub struct Layout {
    pub delimiter: char,
    pub skip_lines: u32,
    pub has_header: bool,
    pub evidence: Vec<DisplayMessage>,
    /// Something here is a guess a person should look at.
    pub unsure: bool,
}

const SAMPLE_RECORDS: usize = 200;

/// Read the first records of `sample` (without its byte order mark).
pub fn sample_records(
    sample: &[u8],
    whole: bool,
    encoding: &'static Encoding,
    delimiter: char,
    skip_lines: u32,
    limit: usize,
) -> Result<Vec<Record>, ImportError> {
    let mut reader = Reader::new(sample, encoding, delimiter, cr_only(sample));
    reader.skip_lines(skip_lines)?;
    let mut records = Vec::new();
    while records.len() < limit {
        match reader.next_record()? {
            Some(record) => records.push(record),
            None => {
                // The last record of a cut sample is probably half a record.
                if !whole && records.len() > 1 {
                    records.pop();
                }
                break;
            }
        }
    }
    Ok(records)
}

pub fn cr_only(sample: &[u8]) -> bool {
    sample.contains(&b'\r') && !sample.contains(&b'\n')
}

/// How many records have the most common number of fields, and that number.
/// Ties go to the wider table.
pub(super) fn common_width(records: &[Record]) -> (usize, usize) {
    let mut counts = std::collections::BTreeMap::<usize, usize>::new();
    for record in records {
        *counts.entry(record.cells.len()).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(width, count)| (count, width))
        .max()
        .unwrap_or((0, 0))
}

fn delimiter_name(delimiter: char) -> DisplayMessage {
    match delimiter {
        ',' => say("workbench.staged_import.delimiter.comma", "comma", &[]),
        ';' => say(
            "workbench.staged_import.delimiter.semicolon",
            "semicolon",
            &[],
        ),
        '\t' => say("workbench.staged_import.delimiter.tab", "tab", &[]),
        '|' => say(
            "workbench.staged_import.delimiter.pipe",
            "vertical bar",
            &[],
        ),
        other => DisplayMessage::raw(other.escape_default().to_string()),
    }
}

/// Work out the delimiter, the lines before the table and the header row.
/// `chosen` fixes the delimiter and `chosen_skip` the lines left out.
pub fn detect_layout(
    sample: &[u8],
    whole: bool,
    encoding: &'static Encoding,
    chosen: Option<char>,
    chosen_skip: Option<u32>,
) -> Result<Layout, ImportError> {
    let mut evidence = Vec::new();
    let mut unsure = false;
    let read = |delimiter: char, skip: u32| {
        sample_records(sample, whole, encoding, delimiter, skip, SAMPLE_RECORDS)
    };

    let base = chosen_skip.unwrap_or(0);

    // Excel's own hint: a first line that says `sep=;`.
    let hint = read('\u{0}', 0)?
        .first()
        .and_then(|record| record.cells.first()?.shown().map(str::to_string))
        .and_then(|line| {
            let mut rest = line.trim_end().strip_prefix("sep=")?.chars();
            let delimiter = rest.next()?;
            rest.next().is_none().then_some(delimiter)
        });
    let (delimiter, mut skip_lines) = if let Some(delimiter) = chosen {
        (delimiter, base.max(u32::from(hint.is_some())))
    } else if let Some(delimiter) = hint {
        evidence.push(say_about(
            "workbench.staged_import.evidence.delimiter_hint",
            "Delimiter {delimiter}: the first line says so.",
            ("delimiter", delimiter_name(delimiter)),
            &[],
        ));
        (delimiter, base.max(1))
    } else {
        // (share of records with the common width, width, delimiter, counts)
        let mut scored = Vec::new();
        for delimiter in DELIMITERS {
            let records = read(delimiter, base)?;
            let (count, width) = common_width(&records);
            if width >= 2 {
                let share = count * 1000 / records.len().max(1);
                scored.push((share, width, delimiter, count, records.len()));
            }
        }
        scored.sort_by_key(|score| std::cmp::Reverse((score.0, score.1)));
        match scored.first() {
            None => {
                evidence.push(say(
                    "workbench.staged_import.evidence.one_column",
                    "One column: no delimiter splits the rows the same way.",
                    &[],
                ));
                unsure = true;
                (',', base)
            }
            Some(&(share, width, delimiter, count, total)) => {
                evidence.push(
                    say_about(
                        "workbench.staged_import.evidence.delimiter",
                        "Delimiter {delimiter}: {count} of the first {total} rows split into {columns} columns.",
                        ("delimiter", delimiter_name(delimiter)),
                        &[
                            ("count", &count),
                            ("total", &total),
                            ("columns", &width),
                        ],
                    ),
                );
                let rival = scored
                    .get(1)
                    .is_some_and(|other| other.0 + 100 >= share && other.1 * 2 > width);
                unsure = share < 800 || rival;
                (delimiter, base)
            }
        }
    };

    if chosen_skip.is_none()
        && let Some((line, why)) = lines_before(&read(delimiter, skip_lines)?)
    {
        skip_lines = line;
        evidence.push(why);
        unsure = true;
    }
    let records = read(delimiter, skip_lines)?;
    let (has_header, why, sure) = detect_header(&records);
    evidence.push(why);
    Ok(Layout {
        delimiter,
        skip_lines,
        has_header,
        evidence,
        unsure: unsure || !sure,
    })
}

/// How many lines to leave out when a title stands above the table.
pub(super) fn lines_before(records: &[Record]) -> Option<(u32, DisplayMessage)> {
    let (_, width) = common_width(records);
    let first_full = records.iter().position(|r| r.cells.len() >= width)?;
    if width < 2 || !(1..=20).contains(&first_full) {
        return None;
    }
    let skip = u32::try_from(records[first_full].line - 1).ok()?;
    let why = say(
        "workbench.staged_import.evidence.lines_before",
        "The table starts on line {line}. The {count} lines above it have fewer values and are left out.",
        &[("line", &(skip + 1)), ("count", &skip)],
    );
    Some((skip, why))
}

/// A value nobody would use as a column name.
fn looks_like_data(cell: &Cell) -> bool {
    match cell {
        Cell::Date(_) | Cell::Error(_) => true,
        Cell::Absent | Cell::Null => false,
        Cell::Text(text) | Cell::Quoted(text) => {
            let text = text.trim();
            decimal(text, NumberStyle::Point).is_some()
                || decimal(text, NumberStyle::Comma).is_some()
                || DateText::read(text).is_some()
        }
    }
}

/// Whether the first record names the columns, why, and whether that is
/// certain.
pub fn detect_header(records: &[Record]) -> (bool, DisplayMessage, bool) {
    let Some((first, rest)) = records.split_first() else {
        return (
            false,
            say(
                "workbench.staged_import.evidence.no_rows",
                "The file has no rows.",
                &[],
            ),
            true,
        );
    };
    let shown = |cell: &Cell| cell.shown().unwrap_or_default().trim().to_string();
    if let Some(cell) = first.cells.iter().find(|cell| looks_like_data(cell)) {
        return (
            false,
            say(
                "workbench.staged_import.evidence.header_is_data",
                "No header row: the first row holds the value {value}.",
                &[("value", &shown(cell))],
            ),
            true,
        );
    }
    let mut names = std::collections::HashSet::new();
    let repeated = first
        .cells
        .iter()
        .map(|cell| shown(cell).to_lowercase())
        .any(|name| !name.is_empty() && !names.insert(name));
    if repeated {
        return (
            true,
            say(
                "workbench.staged_import.evidence.header_repeats",
                "Header row: the first row holds only text, but it repeats a name.",
                &[],
            ),
            false,
        );
    }
    let typed_below = first.cells.iter().enumerate().find_map(|(i, name)| {
        let values: Vec<&Cell> = rest
            .iter()
            .filter_map(|r| r.cells.get(i))
            .filter(|c| c.shown().is_some_and(|s| !s.trim().is_empty()))
            .collect();
        let data = values.iter().filter(|c| looks_like_data(c)).count();
        (!values.is_empty() && data * 2 > values.len()).then(|| shown(name))
    });
    match typed_below {
        Some(name) => (
            true,
            say(
                "workbench.staged_import.evidence.header_typed",
                "Header row: under {name} the rows hold numbers or dates, and the first row does not.",
                &[("name", &name)],
            ),
            true,
        ),
        None => (
            true,
            say(
                "workbench.staged_import.evidence.header_guess",
                "Header row: a guess, because every column holds text.",
                &[],
            ),
            false,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(bytes: &[u8], encoding: &'static Encoding) -> Vec<Record> {
        let mut reader = Reader::new(bytes, encoding, ',', cr_only(bytes));
        let mut out = Vec::new();
        while let Some(record) = reader.next_record().unwrap() {
            out.push(record);
        }
        out
    }

    fn texts(record: &Record) -> Vec<&str> {
        record
            .cells
            .iter()
            .map(|c| c.shown().unwrap_or("<none>"))
            .collect()
    }

    #[test]
    fn quoted_values_keep_newlines_delimiters_and_quotes() {
        let rows = read_all(b"a,\"x, y\r\n\"\"z\"\"\",\"\"\nb,,\n", UTF_8);
        assert_eq!(texts(&rows[0]), ["a", "x, y\r\n\"z\"", ""]);
        assert_eq!(rows[0].cells[2], Cell::Quoted(String::new()));
        assert_eq!(rows[1].cells[1], Cell::Text(String::new()));
        assert_eq!(rows[1].line, 3);
    }

    #[test]
    fn an_unclosed_quote_costs_one_row() {
        let rows = read_all(b"1,a\n2,\"b\n3,c\n4,d\n", UTF_8);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].fault, Some(Reason::OpenQuote));
        assert_eq!(texts(&rows[1]), ["2,\"b"]);
        assert_eq!(texts(&rows[2]), ["3", "c"]);
        assert_eq!(rows[3].line, 4);
    }

    #[test]
    fn text_after_a_quote_is_a_fault_and_a_space_before_one_is_not() {
        let rows = read_all(b"\"5\" pipe,x\na, \"b, c\"\n", UTF_8);
        assert_eq!(rows[0].fault, Some(Reason::TextAfterQuote));
        assert_eq!(rows[1].fault, None);
        assert_eq!(texts(&rows[1]), ["a", "b, c"]);
    }

    #[test]
    fn two_quoted_texts_in_one_value_are_a_fault() {
        let rows = read_all(b"1,\"a\" \"b\nc\"\n2,x\n", UTF_8);
        assert_eq!(rows[0].fault, Some(Reason::TextAfterQuote));
        assert_eq!(texts(&rows[0]), ["1", "a \"b"]);
        assert_eq!(texts(rows.last().unwrap()), ["2", "x"]);
    }

    #[test]
    fn a_row_of_tabs_is_a_row_and_a_blank_line_is_not() {
        let mut reader = Reader::new(b"a\tb\n\t\n\n1\t2\n".as_slice(), UTF_8, '\t', false);
        let mut lines = Vec::new();
        while let Some(record) = reader.next_record().unwrap() {
            lines.push((record.line, record.cells.len()));
        }
        assert_eq!(lines, [(1, 2), (2, 2), (4, 2)]);
        assert_eq!(reader.blank_lines, 1);
    }

    #[test]
    fn a_line_in_another_encoding_is_set_aside_alone() {
        let rows = read_all(b"1,caf\xc3\xa9\n2,caf\xe9\n3,x\n", UTF_8);
        assert_eq!(rows[0].fault, None);
        assert!(matches!(rows[1].fault, Some(Reason::Encoding { .. })));
        assert_eq!(texts(&rows[1]), ["2", "café"]);
        assert_eq!(rows[2].fault, None);
    }

    #[test]
    fn utf16_lines_split_on_whole_characters() {
        // U+0A0A and U+0D0A hold the newline byte inside another character.
        let text = "id,\u{0a0a}\u{0d0a}\r\n2,b\n";
        for encoding in [UTF_16LE, UTF_16BE] {
            let bytes: Vec<u8> = text
                .encode_utf16()
                .flat_map(|u| {
                    if encoding == UTF_16LE {
                        u.to_le_bytes()
                    } else {
                        u.to_be_bytes()
                    }
                })
                .collect();
            let mut reader = Reader::new(bytes.as_slice(), encoding, ',', false);
            let first = reader.next_record().unwrap().unwrap();
            assert_eq!(texts(&first), ["id", "\u{0a0a}\u{0d0a}"]);
            let second = reader.next_record().unwrap().unwrap();
            assert_eq!(texts(&second), ["2", "b"]);
            assert!(reader.next_record().unwrap().is_none());
        }
    }

    #[test]
    fn old_mac_line_ends_and_no_final_newline() {
        let rows = read_all(b"a,b\r1,2\r3,4", UTF_8);
        assert_eq!(rows.len(), 3);
        assert_eq!(texts(&rows[2]), ["3", "4"]);
    }

    #[test]
    fn ragged_rows_are_faults_but_trailing_delimiters_are_not() {
        let mut rows = read_all(b"1,2,3\n1,2\n1,2,3,,\n1,2,3,4\n", UTF_8);
        for row in &mut rows {
            fit(row, 3);
        }
        assert_eq!(rows[0].fault, None);
        assert_eq!(rows[1].fault, Some(Reason::TooFew { have: 2, want: 3 }));
        assert_eq!(rows[2].fault, None);
        assert_eq!(rows[2].cells.len(), 3);
        assert_eq!(rows[3].fault, Some(Reason::TooMany { have: 4, want: 3 }));
    }

    fn layout(text: &str) -> Layout {
        detect_layout(text.as_bytes(), true, UTF_8, None, None).unwrap()
    }

    #[test]
    fn finds_the_delimiter_with_decimal_commas_in_the_way() {
        let found = layout("name;price\nA;1,50\nB;2,75\nC;3,10\n");
        assert_eq!(found.delimiter, ';');
        assert!(found.has_header);
        assert_eq!(found.skip_lines, 0);
    }

    #[test]
    fn finds_a_table_under_a_title() {
        let found = layout("Sales report\nMade on Monday\nid,qty,name\n1,2,a\n2,3,b\n3,4,c\n");
        assert_eq!(found.delimiter, ',');
        assert_eq!(found.skip_lines, 2);
        assert!(found.has_header);
        assert!(found.unsure);
    }

    #[test]
    fn a_first_row_of_values_is_not_a_header() {
        assert!(!layout("1,2024-01-01,a\n2,2024-01-02,b\n").has_header);
        let text_only = layout("name,city\nAda,Paris\nBob,Rome\n");
        assert!(text_only.has_header);
        assert!(text_only.unsure);
    }

    #[test]
    fn excel_separator_line_wins() {
        let found = layout("sep=|\na|b\n1|2\n");
        assert_eq!((found.delimiter, found.skip_lines), ('|', 1));
    }
}
