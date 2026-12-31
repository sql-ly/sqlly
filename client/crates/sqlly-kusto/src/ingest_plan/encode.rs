//! Records as the CSV that is sent: every table column, in table order, so
//! no mapping is needed and no value can land in the wrong one.

use super::reader::Raw;
use super::values::{Notes, Problem, ScalarType, convert};

/// One target column and where its values come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub ty: ScalarType,
    /// Position in the source record; `None` leaves the column empty.
    pub source: Option<usize>,
}

/// Values that cannot be sent as they are, counted per column and problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// Position in the targets.
    pub column: usize,
    pub problem: Problem,
    pub count: u64,
    pub first_record: u64,
    /// The first such value, shortened.
    pub example: String,
}

/// How many values changed in a way worth telling, over the whole file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoteCounts {
    pub null_to_empty: u64,
    pub empty_to_null: u64,
    pub assumed_utc: u64,
    pub rounded: u64,
}

impl NoteCounts {
    fn add(&mut self, notes: Notes) {
        self.null_to_empty += u64::from(notes.null_to_empty);
        self.empty_to_null += u64::from(notes.empty_to_null);
        self.assumed_utc += u64::from(notes.assumed_utc);
        self.rounded += u64::from(notes.rounded);
    }
}

/// CSV ready to send, holding whole records only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chunk {
    pub bytes: Vec<u8>,
    pub records: u64,
    pub first_record: u64,
}

pub struct Encoder {
    targets: Vec<Target>,
    allow_rounding: bool,
    max_bytes: usize,
    chunk: Chunk,
    findings: Vec<Finding>,
    notes: NoteCounts,
    /// The size of everything encoded so far.
    total_bytes: u64,
    largest_record: usize,
}

const EXAMPLE_CHARS: usize = 60;

impl Encoder {
    /// Chunks are cut before they pass `max_bytes`; one longer record is a
    /// chunk of its own.
    pub fn new(targets: Vec<Target>, allow_rounding: bool, max_bytes: usize) -> Self {
        Self {
            targets,
            allow_rounding,
            max_bytes,
            chunk: Chunk::default(),
            findings: Vec::new(),
            notes: NoteCounts::default(),
            total_bytes: 0,
            largest_record: 0,
        }
    }

    /// Add record `number`. Returns the chunk that became full, if one did.
    /// A record with a problem is counted in [`Self::findings`] and left out.
    pub fn push(&mut self, number: u64, values: &[Raw]) -> Option<Chunk> {
        let mut line = Vec::new();
        let mut good = true;
        for (at, target) in self.targets.iter().enumerate() {
            if at > 0 {
                line.push(b',');
            }
            let Some(raw) = target
                .source
                .map(|s| values.get(s).unwrap_or(&Raw::Missing))
            else {
                continue;
            };
            match convert(raw, target.ty, self.allow_rounding) {
                Ok(converted) => {
                    self.notes.add(converted.notes);
                    if let Some(text) = converted.text {
                        push_field(&mut line, &text, target.ty);
                    }
                }
                Err(problem) => {
                    good = false;
                    note_problem(&mut self.findings, at, problem, number, raw);
                }
            }
        }
        if !good {
            return None;
        }
        // An empty line is no record at all.
        if line.is_empty() {
            line.extend_from_slice(b"\"\"");
        }
        line.push(b'\n');
        self.total_bytes += line.len() as u64;
        self.largest_record = self.largest_record.max(line.len());
        let full = (self.chunk.records > 0 && self.chunk.bytes.len() + line.len() > self.max_bytes)
            .then(|| std::mem::take(&mut self.chunk));
        if self.chunk.records == 0 {
            self.chunk.first_record = number;
        }
        self.chunk.records += 1;
        self.chunk.bytes.extend_from_slice(&line);
        full
    }

    /// The last chunk, if any record is left.
    pub fn finish(&mut self) -> Option<Chunk> {
        (self.chunk.records > 0).then(|| std::mem::take(&mut self.chunk))
    }

    pub fn findings(&self) -> &[Finding] {
        &self.findings
    }

    pub fn notes(&self) -> NoteCounts {
        self.notes
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn largest_record(&self) -> usize {
        self.largest_record
    }
}

fn note_problem(
    findings: &mut Vec<Finding>,
    column: usize,
    problem: Problem,
    record: u64,
    raw: &Raw,
) {
    if let Some(found) = findings
        .iter_mut()
        .find(|f| f.column == column && f.problem == problem)
    {
        found.count += 1;
        return;
    }
    let text = match raw {
        Raw::Missing | Raw::Null => "",
        Raw::Text(t) | Raw::JsonString(t) | Raw::Json(t) => t,
    };
    let mut example: String = text.chars().take(EXAMPLE_CHARS).collect();
    if text.chars().nth(EXAMPLE_CHARS).is_some() {
        example.push('…');
    }
    findings.push(Finding {
        column,
        problem,
        count: 1,
        first_record: record,
        example,
    });
}

/// Strings and dynamic values are always quoted: then blanks, line breaks,
/// quotes and a leading byte-order mark are data whatever they are next to.
fn push_field(line: &mut Vec<u8>, text: &str, ty: ScalarType) {
    if !matches!(ty, ScalarType::String | ScalarType::Dynamic) {
        line.extend_from_slice(text.as_bytes());
        return;
    }
    line.push(b'"');
    for byte in text.bytes() {
        if byte == b'"' {
            line.push(b'"');
        }
        line.push(byte);
    }
    line.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::super::reader::{Flow, ReadOptions, TextFormat, for_each_record};
    use super::*;

    fn target(name: &str, ty: ScalarType, source: Option<usize>) -> Target {
        Target {
            name: name.into(),
            ty,
            source,
        }
    }

    #[test]
    fn text_comes_back_out_exactly_as_it_went_in() {
        let nasty = [
            "plain",
            " leading and trailing ",
            "comma, \"quote\" and \\backslash\\",
            "two\nlines\r\nand a lone \r",
            "\u{feff}bom and zero\u{200b}width",
            "Ünïcödé 日本語 العربية 🎉👩‍👩‍👧",
            "-- sqlly grid: lock",
            "",
            "\t",
            "null",
        ];
        let mut encoder = Encoder::new(
            vec![
                target("n", ScalarType::Long, Some(1)),
                target("s", ScalarType::String, Some(0)),
            ],
            false,
            usize::MAX,
        );
        for (at, text) in nasty.iter().enumerate() {
            let row = [Raw::Text((*text).into()), Raw::Text(at.to_string())];
            assert!(encoder.push(at as u64 + 1, &row).is_none());
        }
        let chunk = encoder.finish().unwrap();
        let mut back = Vec::new();
        for_each_record(
            &chunk.bytes[..],
            ReadOptions {
                format: TextFormat::Delimited(b','),
                has_header: false,
            },
            |record| {
                back.push(record.values);
                Flow::Continue
            },
        )
        .unwrap();
        assert_eq!(chunk.records, nasty.len() as u64);
        for (at, text) in nasty.iter().enumerate() {
            assert_eq!(
                back[at],
                [Raw::Text(at.to_string()), Raw::Text((*text).into())]
            );
        }
    }

    #[test]
    fn columns_follow_the_table_not_the_file() {
        let mut encoder = Encoder::new(
            vec![
                target("b", ScalarType::Real, Some(1)),
                target("only in the table", ScalarType::String, None),
                target("a", ScalarType::String, Some(0)),
            ],
            false,
            usize::MAX,
        );
        encoder.push(1, &[Raw::Text("x".into()), Raw::Text("0.1".into())]);
        encoder.push(2, &[Raw::Null, Raw::Null]);
        encoder.push(3, &[Raw::Text("short record".into())]);
        let chunk = encoder.finish().unwrap();
        assert_eq!(
            String::from_utf8(chunk.bytes).unwrap(),
            "0.1,,\"x\"\n,,\"\"\n,,\"short record\"\n"
        );
        assert_eq!(encoder.notes().null_to_empty, 1);
    }

    #[test]
    fn a_null_in_a_one_column_table_is_still_a_record() {
        let mut encoder = Encoder::new(vec![target("n", ScalarType::Long, Some(0))], false, 99);
        encoder.push(1, &[Raw::Null]);
        assert_eq!(encoder.finish().unwrap().bytes, b"\"\"\n");
    }

    #[test]
    fn a_bad_value_is_counted_and_its_record_left_out() {
        let mut encoder = Encoder::new(
            vec![
                target("n", ScalarType::Int, Some(0)),
                target("m", ScalarType::Int, Some(1)),
            ],
            false,
            99,
        );
        for (at, text) in ["1", "x", "y", "99999999999"].iter().enumerate() {
            encoder.push(
                at as u64 + 1,
                &[Raw::Text((*text).into()), Raw::Text("7".into())],
            );
        }
        assert_eq!(encoder.finish().unwrap().bytes, b"1,7\n");
        let found: Vec<_> = encoder
            .findings()
            .iter()
            .map(|f| (f.problem, f.count, f.first_record, f.example.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (Problem::WrongType, 2, 2, "x"),
                (Problem::OutOfRange, 1, 4, "99999999999")
            ]
        );
    }

    #[test]
    fn chunks_hold_whole_records_and_every_record() {
        let mut encoder = Encoder::new(vec![target("s", ScalarType::String, Some(0))], false, 20);
        let mut chunks = Vec::new();
        for n in 1..=10u64 {
            chunks.extend(encoder.push(n, &[Raw::Text(format!("a\n{n:03}"))]));
        }
        chunks.extend(encoder.push(11, &[Raw::Text("longer than a whole chunk may be".into())]));
        chunks.extend(encoder.finish());
        assert_eq!(chunks.iter().map(|c| c.records).sum::<u64>(), 11);
        assert_eq!(chunks[1].first_record, 3);
        let size: usize = chunks.iter().map(|c| c.bytes.len()).sum();
        assert_eq!(size as u64, encoder.total_bytes());
        assert!(chunks[..5].iter().all(|c| c.bytes.len() <= 20));
        assert_eq!(chunks.last().unwrap().records, 1);
    }
}
