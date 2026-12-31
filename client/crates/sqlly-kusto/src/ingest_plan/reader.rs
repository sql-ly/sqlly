//! Records out of delimited text and JSON, one at a time, without losing a
//! digit: a JSON number is kept as the text the file has, never as a float.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, BufRead, Read as _};

/// The service refuses a record past 64 MB, so a longer one is an unclosed
/// quote or bracket.
const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextFormat {
    /// RFC 4180 text with this delimiter.
    Delimited(u8),
    /// JSON objects: one per line, one after another, or in an array.
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadOptions {
    pub format: TextFormat,
    /// Delimited text only: the first record names the columns.
    pub has_header: bool,
}

/// One value as the file has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Raw {
    /// The record has no such field.
    Missing,
    /// JSON `null`.
    Null,
    /// A field of delimited text.
    Text(String),
    /// A JSON string, unescaped.
    JsonString(String),
    /// Any other JSON value, as written.
    Json(String),
}

/// One record: named values for JSON, values in order for delimited text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// 1-based, not counting a header.
    pub number: u64,
    pub names: Option<Vec<String>>,
    pub values: Vec<Raw>,
}

#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// UTF-16 or UTF-32, told by its byte-order mark.
    NotUtf8File,
    /// Bytes that are not UTF-8 in this record (0 is the header).
    NotUtf8 {
        record: u64,
    },
    UnclosedQuote {
        record: u64,
    },
    /// Text after a closing quote, or a quote inside an unquoted field.
    StrayQuote {
        record: u64,
    },
    BadJson {
        record: u64,
        detail: String,
    },
    /// JSON whose records are not objects.
    NotAnObject {
        record: u64,
    },
    RepeatedProperty {
        record: u64,
        name: String,
    },
    RecordTooLarge {
        record: u64,
    },
    /// The callback asked to stop.
    Stopped,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::NotUtf8File => write!(f, "the file is not UTF-8"),
            Self::NotUtf8 { record } => write!(f, "record {record} is not UTF-8"),
            Self::UnclosedQuote { record } => write!(f, "record {record} has an unclosed quote"),
            Self::StrayQuote { record } => write!(f, "record {record} has a misplaced quote"),
            Self::BadJson { record, detail } => write!(f, "record {record}: {detail}"),
            Self::NotAnObject { record } => write!(f, "record {record} is not a JSON object"),
            Self::RepeatedProperty { record, name } => {
                write!(f, "record {record} has the property {name} twice")
            }
            Self::RecordTooLarge { record } => write!(f, "record {record} is too large"),
            Self::Stopped => write!(f, "stopped"),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Whether the callback wants the next record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// End the read; `for_each_record` then returns `Ok`.
    Finish,
    /// End the read as [`ReadError::Stopped`].
    Stop,
}

/// Read every record of `input` into `each`. For delimited text with a
/// header, the header comes first as a record numbered 0. A UTF-8 byte-order
/// mark at the start is dropped: it is not part of the first name or value.
pub fn for_each_record(
    mut input: impl BufRead,
    options: ReadOptions,
    mut each: impl FnMut(Record) -> Flow,
) -> Result<(), ReadError> {
    // Four bytes tell every byte-order mark apart; a slow reader may hand
    // them over in pieces.
    let mut head = Vec::with_capacity(4);
    while head.len() < 4 {
        let available = input.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let take = available.len().min(4 - head.len());
        head.extend_from_slice(&available[..take]);
        input.consume(take);
    }
    if head.starts_with(&[0xFF, 0xFE])
        || head.starts_with(&[0xFE, 0xFF])
        || head.starts_with(&[0, 0, 0xFE, 0xFF])
    {
        return Err(ReadError::NotUtf8File);
    }
    let start = if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    let input = io::Cursor::new(head[start..].to_vec()).chain(input);
    let outcome = match options.format {
        TextFormat::Delimited(delimiter) => {
            read_delimited(input, delimiter, options.has_header, &mut each)
        }
        TextFormat::Json => read_json(input, &mut each),
    };
    match outcome {
        Ok(Flow::Stop) => Err(ReadError::Stopped),
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldState {
    Start,
    Plain,
    Quoted,
    /// A quote was read inside a quoted field: the end of it, or half of `""`.
    QuoteInQuoted,
}

fn read_delimited(
    mut input: impl BufRead,
    delimiter: u8,
    has_header: bool,
    each: &mut impl FnMut(Record) -> Flow,
) -> Result<Flow, ReadError> {
    let mut number = u64::from(!has_header);
    let mut fields: Vec<Raw> = Vec::new();
    let mut field: Vec<u8> = Vec::new();
    let mut state = FieldState::Start;
    let mut size = 0usize;
    // `\r` ends a record on its own and with a `\n` after it.
    let mut after_cr = false;

    fn take(field: &mut Vec<u8>, record: u64) -> Result<Raw, ReadError> {
        String::from_utf8(std::mem::take(field))
            .map(Raw::Text)
            .map_err(|_| ReadError::NotUtf8 { record })
    }

    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            break;
        }
        let length = buffer.len();
        for &byte in buffer {
            if std::mem::take(&mut after_cr) && byte == b'\n' {
                continue;
            }
            size += 1;
            if size > MAX_RECORD_BYTES {
                return Err(if state == FieldState::Quoted {
                    ReadError::UnclosedQuote { record: number }
                } else {
                    ReadError::RecordTooLarge { record: number }
                });
            }
            if state == FieldState::Quoted {
                if byte == b'"' {
                    state = FieldState::QuoteInQuoted;
                } else {
                    field.push(byte);
                }
                continue;
            }
            if byte == b'"' {
                match state {
                    FieldState::Start => state = FieldState::Quoted,
                    FieldState::QuoteInQuoted => {
                        field.push(b'"');
                        state = FieldState::Quoted;
                    }
                    _ => return Err(ReadError::StrayQuote { record: number }),
                }
                continue;
            }
            if byte == delimiter {
                fields.push(take(&mut field, number)?);
                state = FieldState::Start;
                continue;
            }
            if byte == b'\n' || byte == b'\r' {
                after_cr = byte == b'\r';
                size = 0;
                // A line with nothing on it is not a record.
                if fields.is_empty() && state == FieldState::Start {
                    continue;
                }
                fields.push(take(&mut field, number)?);
                state = FieldState::Start;
                let flow = each(Record {
                    number,
                    names: None,
                    values: std::mem::take(&mut fields),
                });
                if flow != Flow::Continue {
                    return Ok(flow);
                }
                number += 1;
                continue;
            }
            if state == FieldState::QuoteInQuoted {
                return Err(ReadError::StrayQuote { record: number });
            }
            state = FieldState::Plain;
            field.push(byte);
        }
        input.consume(length);
    }
    if state == FieldState::Quoted {
        return Err(ReadError::UnclosedQuote { record: number });
    }
    if !fields.is_empty() || state != FieldState::Start {
        fields.push(take(&mut field, number)?);
        return Ok(each(Record {
            number,
            names: None,
            values: fields,
        }));
    }
    Ok(Flow::Continue)
}

fn read_json(
    mut input: impl BufRead,
    each: &mut impl FnMut(Record) -> Flow,
) -> Result<Flow, ReadError> {
    let mut number = 1u64;
    let mut object: Vec<u8> = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    // Some(true) once a `[` opened the file, Some(false) after its `]`.
    let mut array: Option<bool> = None;
    let mut comma = false;
    let bad = |record: u64, detail: &str| ReadError::BadJson {
        record,
        detail: detail.to_string(),
    };
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            break;
        }
        let length = buffer.len();
        for &byte in buffer {
            if depth == 0 {
                match byte {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    _ if array == Some(false) => {
                        return Err(bad(number, "text after the closing bracket"));
                    }
                    b'[' if array.is_none() && number == 1 => array = Some(true),
                    b']' if array == Some(true) && !comma => array = Some(false),
                    b',' if array == Some(true) && number > 1 && !comma => comma = true,
                    b'{' => {
                        if array == Some(true) && number > 1 && !comma {
                            return Err(bad(number, "a comma is missing before this record"));
                        }
                        comma = false;
                        depth = 1;
                        object.push(byte);
                    }
                    _ => return Err(ReadError::NotAnObject { record: number }),
                }
                continue;
            }
            object.push(byte);
            if object.len() > MAX_RECORD_BYTES {
                return Err(ReadError::RecordTooLarge { record: number });
            }
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        let text = String::from_utf8(std::mem::take(&mut object))
                            .map_err(|_| ReadError::NotUtf8 { record: number })?;
                        let flow = each(json_record(number, &text)?);
                        if flow != Flow::Continue {
                            return Ok(flow);
                        }
                        number += 1;
                    }
                }
                _ => {}
            }
        }
        input.consume(length);
    }
    if depth > 0 {
        return Err(bad(number, "the file ends inside this record"));
    }
    if array == Some(true) {
        return Err(bad(number, "the closing bracket is missing"));
    }
    Ok(Flow::Continue)
}

/// Split one JSON object into its properties, values as written.
fn json_record(number: u64, text: &str) -> Result<Record, ReadError> {
    // The parser has the last word on whether this is JSON; the split below
    // may then assume it is.
    serde_json::from_str::<serde::de::IgnoredAny>(text).map_err(|e| ReadError::BadJson {
        record: number,
        detail: e.to_string(),
    })?;
    let broken = || ReadError::BadJson {
        record: number,
        detail: "unreadable property".to_string(),
    };
    let bytes = text.as_bytes();
    let (mut names, mut values) = (Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    let mut at = 1;
    loop {
        at = skip_space(bytes, at);
        match bytes.get(at) {
            Some(b'}') | None => break,
            Some(b',') => {
                at += 1;
                continue;
            }
            _ => {}
        }
        let end = value_end(bytes, at);
        let name: String = serde_json::from_str(&text[at..end]).map_err(|_| broken())?;
        at = skip_space(bytes, end);
        if bytes.get(at) != Some(&b':') {
            return Err(broken());
        }
        at = skip_space(bytes, at + 1);
        let end = value_end(bytes, at);
        let raw = &text[at..end];
        if !seen.insert(name.clone()) {
            return Err(ReadError::RepeatedProperty {
                record: number,
                name,
            });
        }
        names.push(name);
        values.push(if raw == "null" {
            Raw::Null
        } else if raw.starts_with('"') {
            Raw::JsonString(serde_json::from_str(raw).map_err(|_| broken())?)
        } else {
            Raw::Json(raw.to_string())
        });
        at = end;
    }
    Ok(Record {
        number,
        names: Some(names),
        values,
    })
}

fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while matches!(bytes.get(at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        at += 1;
    }
    at
}

/// The end of the JSON value starting at `at`, in text known to be valid.
pub(super) fn value_end(bytes: &[u8], at: usize) -> usize {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut i = at;
    while i < bytes.len() {
        let byte = bytes[i];
        if in_string {
            match byte {
                b'\\' => i += 1,
                b'"' => {
                    in_string = false;
                    if depth == 0 {
                        return i + 1;
                    }
                }
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' if depth == 0 => return i,
                b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return i + 1;
                    }
                }
                b',' | b':' | b' ' | b'\t' | b'\r' | b'\n' if depth == 0 => return i,
                _ => {}
            }
        }
        i += 1;
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &[u8], format: TextFormat, has_header: bool) -> Result<Vec<Record>, ReadError> {
        // Every way of cutting the input must read the same.
        let mut whole = None;
        for capacity in [1, 2, 3, 7, 4096] {
            let mut records = Vec::new();
            let result = for_each_record(
                io::BufReader::with_capacity(capacity, text),
                ReadOptions { format, has_header },
                |record| {
                    records.push(record);
                    Flow::Continue
                },
            );
            result?;
            match &whole {
                None => whole = Some(records),
                Some(first) => assert_eq!(first, &records, "buffer of {capacity}"),
            }
        }
        Ok(whole.unwrap_or_default())
    }

    fn texts(record: &Record) -> Vec<&str> {
        record
            .values
            .iter()
            .map(|v| match v {
                Raw::Text(t) => t.as_str(),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    const CSV: TextFormat = TextFormat::Delimited(b',');

    #[test]
    fn quotes_newlines_delimiters_and_a_bom_are_data_or_nothing() {
        let text =
            "\u{feff}name,note\r\n\"Ann, \"\"A\"\"\",\"line 1\r\nline 2\"\r\n\r\nÅsa 日本 🎉,\n";
        let records = read(text.as_bytes(), CSV, true).unwrap();
        assert_eq!(texts(&records[0]), ["name", "note"]);
        assert_eq!(texts(&records[1]), ["Ann, \"A\"", "line 1\r\nline 2"]);
        assert_eq!(texts(&records[2]), ["Åsa 日本 🎉", ""]);
        assert_eq!(records.len(), 3);
        assert_eq!(records[2].number, 2);
    }

    #[test]
    fn a_lone_quoted_empty_field_is_a_record_and_a_blank_line_is_not() {
        let records = read(b"a\n\"\"\n\nb", CSV, false).unwrap();
        let values: Vec<_> = records.iter().map(texts).collect();
        assert_eq!(values, [vec!["a"], vec![""], vec!["b"]]);
    }

    #[test]
    fn broken_text_is_refused_not_repaired() {
        assert!(matches!(
            read(b"a\n\"open", CSV, false),
            Err(ReadError::UnclosedQuote { record: 2 })
        ));
        assert!(matches!(
            read(b"a\nb\"c", CSV, false),
            Err(ReadError::StrayQuote { record: 2 })
        ));
        assert!(matches!(
            read(b"\"a\"b", CSV, false),
            Err(ReadError::StrayQuote { record: 1 })
        ));
        assert!(matches!(
            read(b"a\ncaf\xe9\n", CSV, false),
            Err(ReadError::NotUtf8 { record: 2 })
        ));
        assert!(matches!(
            read(b"\xff\xfea\0", CSV, false),
            Err(ReadError::NotUtf8File)
        ));
    }

    #[test]
    fn json_numbers_keep_every_digit() {
        let text = br#"{"id":9223372036854775807,"price":0.10,"big":123456789012345678901234567890.5,"s":"a\n\u00e9\"","n":null,"o":{"k":[1,"}"]}}"#;
        let records = read(text, TextFormat::Json, false).unwrap();
        assert_eq!(
            records[0].values,
            [
                Raw::Json("9223372036854775807".into()),
                Raw::Json("0.10".into()),
                Raw::Json("123456789012345678901234567890.5".into()),
                Raw::JsonString("a\né\"".into()),
                Raw::Null,
                Raw::Json(r#"{"k":[1,"}"]}"#.into()),
            ]
        );
    }

    #[test]
    fn json_lines_arrays_and_pretty_printed_records_all_read() {
        for text in [
            "{\"a\":1}\n{\"a\":2}\n",
            "[{\"a\":1},{\"a\":2}]",
            "\u{feff}[\n {\n \"a\" : 1 } ,\r\n {\"a\":2}\n]\n",
            "{\"a\":1} {\"a\":2}",
        ] {
            let records = read(text.as_bytes(), TextFormat::Json, false).unwrap();
            assert_eq!(records.len(), 2, "{text}");
            assert_eq!(records[1].values, [Raw::Json("2".into())], "{text}");
        }
        assert!(read(b"[]", TextFormat::Json, false).unwrap().is_empty());
    }

    #[test]
    fn broken_json_is_refused() {
        for text in [
            "{\"a\":1",
            "[{\"a\":1}",
            "[{\"a\":1},]",
            "[{\"a\":1} {\"a\":2}]",
            "[{\"a\":1}] x",
            "{\"a\":01}",
            "{\"a\":1,\"a\":2}",
            "[1,2]",
            "a,b",
        ] {
            assert!(
                read(text.as_bytes(), TextFormat::Json, false).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn stopping_is_not_finishing() {
        let options = ReadOptions {
            format: CSV,
            has_header: false,
        };
        assert!(for_each_record(&b"a\nb\n"[..], options, |_| Flow::Finish).is_ok());
        assert!(matches!(
            for_each_record(&b"a\nb\n"[..], options, |_| Flow::Stop),
            Err(ReadError::Stopped)
        ));
    }
}
