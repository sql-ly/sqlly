//! What a file holds: its columns, the narrowest type that keeps every value
//! of each, and a few records to look at. The whole file is read, because a
//! type guessed from the first rows is wrong at row one million.

use std::collections::HashMap;
use std::io::BufRead;

use super::reader::{Flow, Raw, ReadError, ReadOptions, Record, TextFormat, for_each_record};
use super::values::{ScalarType, convert};

/// Records kept for the preview.
pub const SAMPLE_RECORDS: usize = 50;
/// Columns past this are not a table: the file is read with the wrong
/// delimiter, or its JSON uses data as property names.
pub const MAX_COLUMNS: usize = 2_000;

/// The types a column may get without being asked, narrowest first.
const GUESSES: [ScalarType; 8] = [
    ScalarType::Bool,
    ScalarType::Long,
    ScalarType::Real,
    ScalarType::Decimal,
    ScalarType::DateTime,
    ScalarType::TimeSpan,
    ScalarType::Guid,
    ScalarType::Dynamic,
];

#[derive(Clone, Debug)]
pub struct SourceColumn {
    /// The name in the file; `Column1` and so on when it has none.
    pub name: String,
    pub inferred: ScalarType,
    /// Records with nothing in this column.
    pub empty: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Survey {
    pub columns: Vec<SourceColumn>,
    pub records: u64,
    /// The first records, each as long as `columns`.
    pub sample: Vec<Vec<Raw>>,
    /// Records with more or fewer fields than the first, for delimited text.
    pub uneven: Option<Uneven>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uneven {
    pub first_record: u64,
    pub expected: usize,
    pub found: usize,
    pub records: u64,
}

#[derive(Debug)]
pub enum SurveyError {
    Read(ReadError),
    /// No records at all.
    Empty,
    TooManyColumns,
}

struct Tracker {
    name: String,
    /// Bit per entry of [`GUESSES`].
    fits: u8,
    present: u64,
}

impl Tracker {
    fn new(name: String) -> Self {
        Self {
            name,
            fits: u8::MAX,
            present: 0,
        }
    }

    fn see(&mut self, raw: &Raw) {
        let text = match raw {
            Raw::Missing | Raw::Null => return,
            Raw::Text(t) | Raw::JsonString(t) | Raw::Json(t) => t,
        };
        if text.is_empty() {
            return;
        }
        self.present += 1;
        for (bit, ty) in GUESSES.into_iter().enumerate() {
            if self.fits & (1 << bit) != 0 && !suggests(raw, text, ty) {
                self.fits &= !(1 << bit);
            }
        }
    }

    fn inferred(&self) -> ScalarType {
        if self.present == 0 {
            return ScalarType::String;
        }
        GUESSES
            .into_iter()
            .enumerate()
            .find(|(bit, _)| self.fits & (1 << bit) != 0)
            .map_or(ScalarType::String, |(_, ty)| ty)
    }
}

/// Whether a value looks like a `ty`, which is stricter than whether it can
/// be stored as one: `007` can be the number 7 but is somebody's code.
fn suggests(raw: &Raw, text: &str, ty: ScalarType) -> bool {
    // Surrounding blanks would be lost by any type but string.
    if text.trim() != text {
        return false;
    }
    let quoted = matches!(raw, Raw::JsonString(_));
    let digits = text.trim_start_matches('-');
    let padded =
        digits.len() > 1 && digits.starts_with('0') && digits.as_bytes()[1].is_ascii_digit();
    let looks = match ty {
        ScalarType::Bool => {
            !quoted && matches!(text.to_ascii_lowercase().as_str(), "true" | "false")
        }
        ScalarType::Long => !quoted && !text.contains('.') && !text.starts_with('+') && !padded,
        ScalarType::Real | ScalarType::Decimal => !quoted && !text.starts_with('+') && !padded,
        ScalarType::TimeSpan => text.matches(':').count() == 2,
        ScalarType::Guid => text.len() == 36,
        ScalarType::Dynamic => !quoted && text.starts_with(['{', '[']),
        _ => true,
    };
    if !looks {
        return false;
    }
    // Digits a dynamic column would round do not make an object a string; the
    // check of the values reports them.
    if ty == ScalarType::Dynamic {
        return matches!(raw, Raw::Json(_))
            || serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
    }
    convert(raw, ty, false).is_ok()
}

/// Read all of `input`. `progress` gets the record count from time to time
/// and returns whether to go on.
pub fn survey(
    input: impl BufRead,
    options: ReadOptions,
    mut progress: impl FnMut(u64) -> bool,
) -> Result<Survey, SurveyError> {
    let mut out = Survey::default();
    let mut trackers: Vec<Tracker> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    let mut too_many = false;
    let outcome = for_each_record(input, options, |record| {
        if record.number == 0 {
            trackers = header(&record).into_iter().map(Tracker::new).collect();
            too_many = trackers.len() > MAX_COLUMNS;
            return if too_many {
                Flow::Finish
            } else {
                Flow::Continue
            };
        }
        out.records += 1;
        if out.records.is_multiple_of(10_000) && !progress(out.records) {
            return Flow::Stop;
        }
        match &record.names {
            Some(names) => {
                for (name, value) in names.iter().zip(&record.values) {
                    let at = *by_name.entry(name.clone()).or_insert_with(|| {
                        trackers.push(Tracker::new(name.clone()));
                        trackers.len() - 1
                    });
                    trackers[at].see(value);
                }
            }
            None => {
                if trackers.is_empty() {
                    trackers = (1..=record.values.len())
                        .map(|n| Tracker::new(format!("Column{n}")))
                        .collect();
                }
                if record.values.len() != trackers.len() {
                    out.uneven
                        .get_or_insert(Uneven {
                            first_record: record.number,
                            expected: trackers.len(),
                            found: record.values.len(),
                            records: 0,
                        })
                        .records += 1;
                }
                for (tracker, value) in trackers.iter_mut().zip(&record.values) {
                    tracker.see(value);
                }
            }
        }
        if trackers.len() > MAX_COLUMNS {
            too_many = true;
            return Flow::Finish;
        }
        if out.sample.len() < SAMPLE_RECORDS {
            out.sample.push(arrange(record, &by_name, trackers.len()));
        }
        Flow::Continue
    });
    outcome.map_err(SurveyError::Read)?;
    if too_many {
        return Err(SurveyError::TooManyColumns);
    }
    if out.records == 0 {
        return Err(SurveyError::Empty);
    }
    for row in &mut out.sample {
        row.resize(trackers.len(), Raw::Missing);
    }
    out.columns = trackers
        .iter()
        .map(|t| SourceColumn {
            name: t.name.clone(),
            inferred: t.inferred(),
            empty: out.records - t.present,
        })
        .collect();
    Ok(out)
}

/// The names a header record gives, never blank and never twice.
fn header(record: &Record) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (at, value) in record.values.iter().enumerate() {
        let name = match value {
            Raw::Text(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => format!("Column{}", at + 1),
        };
        names.push(unused(&name, &names));
    }
    names
}

fn unused(name: &str, taken: &[String]) -> String {
    if !taken.iter().any(|t| t == name) {
        return name.to_string();
    }
    (2..)
        .map(|n| format!("{name}_{n}"))
        .find(|candidate| !taken.contains(candidate))
        .unwrap_or_default()
}

/// A record's values in column order.
pub fn arrange(record: Record, by_name: &HashMap<String, usize>, columns: usize) -> Vec<Raw> {
    match record.names {
        None => record.values,
        Some(names) => {
            let mut row = vec![Raw::Missing; columns];
            for (name, value) in names.iter().zip(record.values) {
                if let Some(slot) = by_name.get(name).and_then(|at| row.get_mut(*at)) {
                    *slot = value;
                }
            }
            row
        }
    }
}

/// `name` with the characters Kusto refuses in a column name replaced, kept
/// apart from the names already in `taken`.
pub fn column_name(name: &str, taken: &[String]) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '_' | ' ' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(1000)
        .collect();
    let cleaned = if cleaned.is_empty() {
        "Column".to_string()
    } else {
        cleaned
    };
    unused(&cleaned, taken)
}

/// How a file's format reads from its name, when it says.
pub fn format_of(file_name: &str) -> Option<TextFormat> {
    let name = file_name.to_ascii_lowercase();
    Some(match name.rsplit_once('.')?.1 {
        "csv" => TextFormat::Delimited(b','),
        "tsv" | "tab" => TextFormat::Delimited(b'\t'),
        "psv" => TextFormat::Delimited(b'|'),
        "json" | "jsonl" | "ndjson" | "multijson" => TextFormat::Json,
        _ => return None,
    })
}

/// How pasted text reads: JSON, or the delimiter its first line has most of.
pub fn format_of_text(text: &str) -> TextFormat {
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if text.starts_with(['{', '[']) {
        return TextFormat::Json;
    }
    let line = text.lines().next().unwrap_or_default();
    let best = (*b"\t,;|")
        .into_iter()
        .map(|d| (line.bytes().filter(|b| *b == d).count(), d))
        .rev()
        .max_by_key(|(count, _)| *count);
    match best {
        Some((count, delimiter)) if count > 0 => TextFormat::Delimited(delimiter),
        _ => TextFormat::Delimited(b','),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(text: &str, format: TextFormat, has_header: bool) -> Survey {
        survey(text.as_bytes(), ReadOptions { format, has_header }, |_| {
            true
        })
        .unwrap()
    }

    fn types(survey: &Survey) -> Vec<(&str, &str)> {
        survey
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.inferred.kql()))
            .collect()
    }

    #[test]
    fn a_type_is_offered_only_when_no_value_would_change() {
        let csv = "id,zip,price,exact,big,when,span,ok,who,props,note\n\
            1,00501,0.5,0.30000000000000004,1,2026-12-24T01:02:03Z,00:00:01,true,74be27de-1e4e-49d9-b579-fe0b331d3642,\"{\"\"a\"\":1}\",x\n\
            2,10001,3,1,9223372036854775808,2026-12-25,1.00:00:00,FALSE,74be27de-1e4e-49d9-b579-fe0b331d3643,[],\n";
        let survey = of(csv, TextFormat::Delimited(b','), true);
        assert_eq!(
            types(&survey),
            [
                ("id", "long"),
                ("zip", "string"),
                ("price", "real"),
                ("exact", "real"),
                ("big", "decimal"),
                ("when", "datetime"),
                ("span", "timespan"),
                ("ok", "bool"),
                ("who", "guid"),
                ("props", "dynamic"),
                ("note", "string"),
            ]
        );
        assert_eq!(survey.columns[10].empty, 1);
        assert_eq!(survey.records, 2);
    }

    #[test]
    fn the_last_record_can_change_the_type() {
        let mut csv = String::from("n\n");
        for _ in 0..20_000 {
            csv.push_str("1\n");
        }
        csv.push_str("one\n");
        let survey = of(&csv, TextFormat::Delimited(b','), true);
        assert_eq!(types(&survey), [("n", "string")]);
        assert_eq!(survey.records, 20_001);
        assert_eq!(survey.sample.len(), SAMPLE_RECORDS);
    }

    #[test]
    fn json_columns_come_from_every_record() {
        let survey = of(
            "{\"a\":1,\"s\":\"1\"}\n{\"b\":true,\"a\":1.5}",
            TextFormat::Json,
            false,
        );
        assert_eq!(
            types(&survey),
            [("a", "real"), ("s", "string"), ("b", "bool")]
        );
        assert_eq!(
            survey.sample[0],
            [
                Raw::Json("1".into()),
                Raw::JsonString("1".into()),
                Raw::Missing
            ]
        );
    }

    #[test]
    fn odd_headers_and_uneven_records_are_reported() {
        let survey = of("a,a,,b\n1,2,3,4\n1,2\n", TextFormat::Delimited(b','), true);
        let names: Vec<_> = survey.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "a_2", "Column3", "b"]);
        assert_eq!(
            survey.uneven,
            Some(Uneven {
                first_record: 2,
                expected: 4,
                found: 2,
                records: 1
            })
        );
        assert_eq!(column_name("price ($)", &[]), "price ___");
        assert_eq!(column_name("a", &["a".to_string()]), "a_2");
    }

    #[test]
    fn stopping_and_nothing_to_load_are_errors() {
        let options = ReadOptions {
            format: TextFormat::Delimited(b','),
            has_header: true,
        };
        assert!(matches!(
            survey(&b"a,b\n"[..], options, |_| true),
            Err(SurveyError::Empty)
        ));
        let many = "x\n".repeat(20_000);
        assert!(matches!(
            survey(many.as_bytes(), options, |_| false),
            Err(SurveyError::Read(ReadError::Stopped))
        ));
    }

    #[test]
    fn formats_are_read_from_the_name_or_the_text() {
        assert_eq!(format_of("A.CSV"), Some(TextFormat::Delimited(b',')));
        assert_eq!(format_of("a.ndjson"), Some(TextFormat::Json));
        assert_eq!(format_of("a.parquet"), None);
        assert_eq!(format_of_text("a\tb,c\td"), TextFormat::Delimited(b'\t'));
        assert_eq!(format_of_text(" [ {} ]"), TextFormat::Json);
        assert_eq!(format_of_text("one"), TextFormat::Delimited(b','));
    }
}
