use crate::commands;
use serde_json::{Value, json};
use sqlly_core::{CellValue, ResultColumn};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, Default)]
pub enum OutputFormat {
    #[default]
    Table,
    Csv,
    Tsv,
    Json,
    Jsonl,
    Md,
}

#[derive(Debug, Clone)]
pub struct ResultSet {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    pub rows_affected: Option<u64>,
    pub truncated: bool,
}

pub fn render(format: OutputFormat, sets: &[ResultSet]) -> String {
    match format {
        OutputFormat::Table => render_table(sets, false),
        OutputFormat::Md => render_table(sets, true),
        OutputFormat::Csv => render_delimited(sets, b','),
        OutputFormat::Tsv => render_delimited(sets, b'\t'),
        OutputFormat::Json => render_json(sets),
        OutputFormat::Jsonl => render_jsonl(sets),
    }
}

pub fn render_json_value(sets: &[ResultSet]) -> Value {
    json!({ "result_sets": sets.iter().map(result_set_json).collect::<Vec<_>>() })
}

fn render_table(sets: &[ResultSet], markdown: bool) -> String {
    use comfy_table::presets::{ASCII_MARKDOWN, UTF8_FULL_CONDENSED};
    use comfy_table::{Cell, ContentArrangement, Table};

    let mut out = String::new();
    for (idx, set) in sets.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mut table = Table::new();
        table.load_style(if markdown {
            ASCII_MARKDOWN
        } else {
            UTF8_FULL_CONDENSED
        });
        table.set_content_arrangement(ContentArrangement::Disabled);
        table.set_header(set.columns.iter().map(|c| c.name.as_str()));
        for row in &set.rows {
            table.add_row(row.iter().map(|cell| {
                let text = commands::cell_display(cell);
                if markdown {
                    Cell::new(text.replace('|', "\\|"))
                } else {
                    Cell::new(text)
                }
            }));
        }
        out.push_str(&table.to_string());
        out.push('\n');
        out.push_str(&format!("({} rows)", set.rows.len()));
        if set.truncated {
            out.push_str(" (truncated at --limit)");
        }
        if let Some(affected) = set.rows_affected {
            out.push_str(&format!("\n({affected} rows affected)"));
        }
    }
    out
}

const CSV_BUF_CAPACITY: usize = 64 * 1024;

#[inline]
fn write_i64_bytes(out: &mut Vec<u8>, n: i64) {
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    let neg = n < 0;
    let mut v = n.unsigned_abs();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    out.extend_from_slice(&buf[pos..]);
}

#[inline]
fn write_i64_str(out: &mut String, n: i64) {
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    let neg = n < 0;
    let mut v = n.unsigned_abs();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    out.push_str(std::str::from_utf8(&buf[pos..]).expect("ASCII digits are valid UTF-8"));
}

#[inline]
fn write_json_escaped_bytes(out: &mut Vec<u8>, s: &str) {
    const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
    out.push(b'"');
    let bytes = s.as_bytes();
    let mut last = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            b'\x08' => Some(b"\\b"),
            b'\x0C' => Some(b"\\f"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0x00..=0x1F => {
                out.extend_from_slice(&bytes[last..i]);
                let seq = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX_LOWER[(b >> 4) as usize],
                    HEX_LOWER[(b & 0x0F) as usize],
                ];
                out.extend_from_slice(&seq);
                last = i + 1;
                continue;
            }
            _ => None,
        };
        if let Some(rep) = esc {
            out.extend_from_slice(&bytes[last..i]);
            out.extend_from_slice(rep);
            last = i + 1;
        }
    }
    out.extend_from_slice(&bytes[last..]);
    out.push(b'"');
}

fn precompute_jsonl_key_prefixes(columns: &[ResultColumn]) -> Vec<Vec<u8>> {
    let names = dedup_column_names(columns);
    names
        .iter()
        .enumerate()
        .map(|(idx, name)| {
            let mut key = Vec::with_capacity(name.len() + 4);
            if idx > 0 {
                key.push(b',');
            }
            write_json_escaped_bytes(&mut key, name);
            key.push(b':');
            key
        })
        .collect()
}

fn write_jsonl_cell(out: &mut Vec<u8>, cell: &CellValue) {
    match cell {
        CellValue::Null => out.extend_from_slice(b"null"),
        CellValue::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        CellValue::I64(n) => write_i64_bytes(out, *n),
        CellValue::F64(x) if x.is_finite() => {
            serde_json::to_writer(&mut *out, x).expect("write finite f64 to Vec<u8>");
        }
        CellValue::F64(x) => {
            out.extend_from_slice(if x.is_nan() {
                b"\"NaN\""
            } else if x.is_sign_positive() {
                b"\"inf\""
            } else {
                b"\"-inf\""
            });
        }
        CellValue::String(s) => write_json_escaped_bytes(out, s),
        CellValue::Bytes(bytes) => {
            out.push(b'"');
            commands::write_hex_bytes_vec(out, bytes);
            out.push(b'"');
        }
    }
}

fn write_jsonl_row(out: &mut Vec<u8>, key_prefixes: &[Vec<u8>], row: &[CellValue]) {
    out.push(b'{');
    for (idx, cell) in row.iter().enumerate() {
        if let Some(prefix) = key_prefixes.get(idx) {
            out.extend_from_slice(prefix);
        } else {
            if idx > 0 {
                out.push(b',');
            }
            out.extend_from_slice(b"\"col_");
            write_i64_bytes(out, idx as i64);
            out.extend_from_slice(b"\":");
        }
        write_jsonl_cell(out, cell);
    }
    out.push(b'}');
}

fn csv_cell_into(out: &mut String, cell: &CellValue) {
    match cell {
        CellValue::Null => {}
        CellValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        CellValue::I64(n) => write_i64_str(out, *n),
        CellValue::F64(x) => {
            use std::fmt::Write;
            let _ = write!(out, "{x}");
        }
        CellValue::String(text) => {
            if sqlly_core::formula_guard::needs_formula_guard(text) {
                out.push('\'');
            }
            out.push_str(text);
        }
        CellValue::Bytes(bytes) => commands::write_hex_bytes(out, bytes),
    }
}

fn fill_csv_fields(fields: &mut Vec<String>, row: &[CellValue]) {
    if fields.len() < row.len() {
        fields.resize_with(row.len(), String::new);
    }
    for (slot, cell) in fields.iter_mut().zip(row.iter()) {
        slot.clear();
        csv_cell_into(slot, cell);
    }
}

/// A cut result in a format other programs read: the note goes beside the
/// rows, not among them.
fn note_cut() {
    eprintln!("note: a result stopped at the row limit; there are more rows");
}

fn render_delimited(sets: &[ResultSet], delimiter: u8) -> String {
    let mut out = String::new();
    let mut fields: Vec<String> = Vec::new();
    for (idx, set) in sets.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mut writer = csv::WriterBuilder::new()
            .has_headers(true)
            .delimiter(delimiter)
            .buffer_capacity(CSV_BUF_CAPACITY)
            .from_writer(Vec::new());
        let headers: Vec<_> = set.columns.iter().map(|c| c.name.as_str()).collect();
        writer.write_record(&headers).expect("csv header");
        for row in &set.rows {
            fill_csv_fields(&mut fields, row);
            writer.write_record(&fields[..row.len()]).expect("csv row");
        }
        out.push_str(&String::from_utf8(writer.into_inner().expect("csv bytes")).expect("utf8"));
        if set.truncated {
            note_cut();
        }
    }
    out.trim_end().to_string()
}

fn render_json(sets: &[ResultSet]) -> String {
    serde_json::to_string_pretty(&render_json_value(sets)).expect("json")
}

fn render_jsonl(sets: &[ResultSet]) -> String {
    let Some(set) = sets.first() else {
        return String::new();
    };
    if set.rows.is_empty() {
        return String::new();
    }
    let key_prefixes = precompute_jsonl_key_prefixes(&set.columns);
    let mut buf = Vec::with_capacity(set.rows.len() * (set.columns.len() * 16 + 4));
    for (idx, row) in set.rows.iter().enumerate() {
        if idx > 0 {
            buf.push(b'\n');
        }
        write_jsonl_row(&mut buf, &key_prefixes, row);
    }
    String::from_utf8(buf).expect("jsonl utf8")
}

/// Row-at-a-time renderer for the formats that need no look-ahead (CSV, TSV,
/// JSON Lines). Produces the same text as [`render`] for those formats, so
/// `query --limit 0` can export a result of any size in constant memory.
pub struct StreamWriter<W: std::io::Write> {
    sink: StreamSink<W>,
    /// Result-set index currently being written, if any.
    current: Option<usize>,
    sets_begun: usize,
    jsonl_key_prefixes: Vec<Vec<u8>>,
}

enum DelimitedState<W: std::io::Write> {
    Idle(W),
    Active(Box<csv::Writer<W>>),
    /// Transient placeholder during state transitions; never observable outside
    /// a method call.
    Transition,
}

impl<W: std::io::Write> DelimitedState<W> {
    fn finish_active(&mut self) -> std::io::Result<&mut W> {
        let prev = std::mem::replace(self, Self::Transition);
        let out = match prev {
            Self::Idle(w) => w,
            Self::Active(mut writer) => {
                writer.flush()?;
                writer.into_inner().map_err(|e| e.into_error())?
            }
            Self::Transition => unreachable!("DelimitedState left in Transition"),
        };
        *self = Self::Idle(out);
        match self {
            Self::Idle(w) => Ok(w),
            _ => unreachable!(),
        }
    }

    fn activate(&mut self, delimiter: u8) -> std::io::Result<&mut csv::Writer<W>> {
        if matches!(self, Self::Idle(_)) {
            let prev = std::mem::replace(self, Self::Transition);
            let Self::Idle(out) = prev else {
                unreachable!()
            };
            let writer = csv::WriterBuilder::new()
                .has_headers(false)
                .delimiter(delimiter)
                .buffer_capacity(CSV_BUF_CAPACITY)
                .from_writer(out);
            *self = Self::Active(Box::new(writer));
        }
        match self {
            Self::Active(writer) => Ok(writer),
            _ => unreachable!(),
        }
    }
}

enum StreamSink<W: std::io::Write> {
    Delimited {
        delimiter: u8,
        state: DelimitedState<W>,
        fields: Vec<String>,
    },
    Lines {
        out: W,
        line_buf: Vec<u8>,
    },
}

impl<W: std::io::Write> StreamWriter<W> {
    /// `None` for formats that must see the whole result first.
    pub fn new(format: OutputFormat, out: W) -> Option<Self> {
        let sink = match format {
            OutputFormat::Csv => StreamSink::Delimited {
                delimiter: b',',
                state: DelimitedState::Idle(out),
                fields: Vec::new(),
            },
            OutputFormat::Tsv => StreamSink::Delimited {
                delimiter: b'\t',
                state: DelimitedState::Idle(out),
                fields: Vec::new(),
            },
            OutputFormat::Jsonl => StreamSink::Lines {
                out,
                line_buf: Vec::with_capacity(512),
            },
            OutputFormat::Table | OutputFormat::Md | OutputFormat::Json => return None,
        };
        Some(Self {
            sink,
            current: None,
            sets_begun: 0,
            jsonl_key_prefixes: Vec::new(),
        })
    }

    /// Start result set `index`. CSV/TSV write a blank separator line before
    /// every set after the first, then the header; JSON Lines keeps only the
    /// first set (as [`render`] does).
    pub fn begin_set(&mut self, index: usize, columns: &[ResultColumn]) -> std::io::Result<()> {
        self.current = Some(index);
        match &mut self.sink {
            StreamSink::Delimited {
                delimiter, state, ..
            } => {
                let out = state.finish_active()?;
                if self.sets_begun > 0 {
                    out.write_all(b"\n")?;
                }
                let writer = state.activate(*delimiter)?;
                writer.write_record(columns.iter().map(|c| c.name.as_str()))?;
            }
            StreamSink::Lines { .. } => {
                if index == 0 {
                    self.jsonl_key_prefixes = precompute_jsonl_key_prefixes(columns);
                }
            }
        }
        self.sets_begun += 1;
        Ok(())
    }

    pub fn row(&mut self, index: usize, row: &[CellValue]) -> std::io::Result<()> {
        match &mut self.sink {
            StreamSink::Delimited {
                delimiter,
                state,
                fields,
            } => {
                let writer = state.activate(*delimiter)?;
                fill_csv_fields(fields, row);
                writer.write_record(&fields[..row.len()])?;
            }
            StreamSink::Lines { out, line_buf } => {
                if index != 0 {
                    return Ok(());
                }
                line_buf.clear();
                write_jsonl_row(line_buf, &self.jsonl_key_prefixes, row);
                line_buf.push(b'\n');
                out.write_all(line_buf)?;
            }
        }
        Ok(())
    }

    /// Close the current set; `truncated` says so on stderr.
    pub fn end_set(&mut self, truncated: bool) -> std::io::Result<()> {
        self.current = None;
        if let StreamSink::Delimited { state, .. } = &mut self.sink {
            state.finish_active()?;
        }
        if truncated {
            note_cut();
        }
        Ok(())
    }

    pub fn current_set(&self) -> Option<usize> {
        self.current
    }

    pub fn finish(mut self) -> std::io::Result<()> {
        match &mut self.sink {
            StreamSink::Delimited { state, .. } => {
                let out = state.finish_active()?;
                out.flush()
            }
            StreamSink::Lines { out, .. } => out.flush(),
        }
    }
}

fn result_set_json(set: &ResultSet) -> Value {
    json!({
        "columns": set.columns.iter().map(|c| json!({
            "name": c.name,
            "data_type": c.data_type,
            "nullable": c.nullable,
        })).collect::<Vec<_>>(),
        "rows": set.rows.iter().map(|row| row.iter().map(cell_json).collect::<Vec<_>>()).collect::<Vec<_>>(),
        "rows_affected": set.rows_affected,
        "truncated": set.truncated,
    })
}

fn cell_json(cell: &CellValue) -> Value {
    match cell {
        CellValue::Null => Value::Null,
        CellValue::Bool(b) => json!(b),
        CellValue::I64(n) => json!(n),
        CellValue::F64(x) if x.is_finite() => json!(x),
        CellValue::F64(x) => Value::String(x.to_string()),
        CellValue::String(s) => Value::String(s.clone()),
        CellValue::Bytes(_) => Value::String(commands::cell_display(cell)),
    }
}

fn dedup_column_names(columns: &[ResultColumn]) -> Vec<String> {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    columns
        .iter()
        .map(|c| {
            let base = c.name.clone();
            let count = seen.entry(base.clone()).or_insert(0);
            *count += 1;
            if *count == 1 {
                base
            } else {
                format!("{base}_{count}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_set() -> ResultSet {
        ResultSet {
            columns: vec![
                ResultColumn {
                    name: "a".into(),
                    data_type: "int".into(),
                    nullable: true,
                },
                ResultColumn {
                    name: "b".into(),
                    data_type: "text".into(),
                    nullable: true,
                },
            ],
            rows: vec![
                vec![CellValue::I64(1), CellValue::Null],
                vec![CellValue::I64(2), CellValue::String("héllo 🐘".into())],
            ],
            rows_affected: None,
            truncated: false,
        }
    }

    #[test]
    fn table_renders_null_and_unicode() {
        let text = render(OutputFormat::Table, &[sample_set()]);
        assert!(text.contains("NULL"));
        assert!(text.contains("héllo 🐘"));
        assert_eq!(text.lines().filter(|l| l.contains('─')).count(), 2);
    }

    #[test]
    fn csv_quotes_commas_and_newlines() {
        let set = ResultSet {
            columns: vec![ResultColumn {
                name: "x".into(),
                data_type: "text".into(),
                nullable: true,
            }],
            rows: vec![
                vec![CellValue::String("a,b".into())],
                vec![CellValue::String("line\n2".into())],
            ],
            rows_affected: None,
            truncated: false,
        };
        let text = render(OutputFormat::Csv, &[set]);
        assert!(text.contains("\"a,b\""));
        assert!(text.contains("\"line\n2\""));
    }

    #[test]
    fn csv_null_is_empty_field() {
        let text = render(OutputFormat::Csv, &[sample_set()]);
        assert!(text.starts_with("a,b\n1,"));
    }

    #[test]
    fn tsv_separates_with_tabs() {
        let text = render(OutputFormat::Tsv, &[sample_set()]);
        assert!(text.starts_with("a\tb\n1\t\n2\t"));
        assert!(!text.contains(','));
    }

    #[test]
    fn csv_guards_spreadsheet_formulas_but_not_numbers() {
        let set = ResultSet {
            columns: vec![
                ResultColumn {
                    name: "x".into(),
                    data_type: "text".into(),
                    nullable: true,
                },
                ResultColumn {
                    name: "n".into(),
                    data_type: "int".into(),
                    nullable: true,
                },
            ],
            rows: vec![
                vec![CellValue::String("=1+1".into()), CellValue::I64(-5)],
                vec![CellValue::String("-12.5".into()), CellValue::F64(-0.5)],
                vec![CellValue::String("@cmd".into()), CellValue::Bool(true)],
            ],
            rows_affected: None,
            truncated: false,
        };
        let text = render(OutputFormat::Csv, &[set]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], "'=1+1,-5");
        assert_eq!(lines[2], "-12.5,-0.5");
        assert_eq!(lines[3], "'@cmd,true");
    }

    #[test]
    fn json_types_are_preserved() {
        let value = render_json_value(&[sample_set()]);
        assert_eq!(value["result_sets"][0]["rows"][0][1], Value::Null);
        assert_eq!(value["result_sets"][0]["rows"][1][0], json!(2));
    }

    #[test]
    fn jsonl_one_object_per_row_with_dedup_columns() {
        let set = ResultSet {
            columns: vec![
                ResultColumn {
                    name: "x".into(),
                    data_type: "int".into(),
                    nullable: false,
                },
                ResultColumn {
                    name: "x".into(),
                    data_type: "int".into(),
                    nullable: false,
                },
            ],
            rows: vec![vec![CellValue::I64(1), CellValue::I64(2)]],
            rows_affected: None,
            truncated: false,
        };
        let text = render(OutputFormat::Jsonl, &[set]);
        let line: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert!(line.get("x").is_some());
        assert!(line.get("x_2").is_some());
        assert_eq!(text.lines().count(), 1);
    }

    #[test]
    fn jsonl_escapes_all_cell_types_and_control_chars() {
        let set = ResultSet {
            columns: vec![
                ResultColumn {
                    name: "k\"1".into(),
                    data_type: "text".into(),
                    nullable: true,
                },
                ResultColumn {
                    name: "i".into(),
                    data_type: "bigint".into(),
                    nullable: true,
                },
                ResultColumn {
                    name: "f".into(),
                    data_type: "float".into(),
                    nullable: true,
                },
                ResultColumn {
                    name: "b".into(),
                    data_type: "varbinary".into(),
                    nullable: true,
                },
                ResultColumn {
                    name: "flag".into(),
                    data_type: "bit".into(),
                    nullable: true,
                },
            ],
            rows: vec![
                vec![
                    CellValue::String("a\"b\\c\n\r\t\x08\x0C\x01".into()),
                    CellValue::I64(i64::MIN),
                    CellValue::F64(1.25),
                    CellValue::Bytes(vec![0xDE, 0xAD, 0x00, 0xFF]),
                    CellValue::Bool(true),
                ],
                vec![
                    CellValue::Null,
                    CellValue::I64(0),
                    CellValue::F64(f64::NAN),
                    CellValue::F64(f64::INFINITY),
                    CellValue::F64(f64::NEG_INFINITY),
                ],
            ],
            rows_affected: None,
            truncated: false,
        };
        let buffered = render(OutputFormat::Jsonl, std::slice::from_ref(&set));
        let streamed = stream(OutputFormat::Jsonl, std::slice::from_ref(&set));
        assert_eq!(streamed, format!("{buffered}\n"));
        let lines: Vec<Value> = buffered
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json"))
            .collect();
        assert_eq!(lines[0]["k\"1"], "a\"b\\c\n\r\t\x08\x0C\x01");
        assert_eq!(lines[0]["i"], i64::MIN);
        assert_eq!(lines[0]["f"], 1.25);
        assert_eq!(lines[0]["b"], "0xDEAD00FF");
        assert_eq!(lines[0]["flag"], true);
        assert_eq!(lines[1]["k\"1"], Value::Null);
        assert_eq!(lines[1]["f"], "NaN");
        assert_eq!(lines[1]["b"], "inf");
        assert_eq!(lines[1]["flag"], "-inf");
    }

    fn stream(format: OutputFormat, sets: &[ResultSet]) -> String {
        let mut out = Vec::new();
        let mut writer = StreamWriter::new(format, &mut out).expect("streamable");
        for (index, set) in sets.iter().enumerate() {
            writer.begin_set(index, &set.columns).unwrap();
            for row in &set.rows {
                writer.row(index, row).unwrap();
            }
            writer.end_set(set.truncated).unwrap();
        }
        writer.finish().unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn streamed_output_matches_buffered_render() {
        let mut second = sample_set();
        second.truncated = true;
        second.rows.push(vec![
            CellValue::I64(3),
            CellValue::String("=cmd, \"quoted\"\nline".into()),
        ]);
        let sets = [sample_set(), second];
        for format in [OutputFormat::Csv, OutputFormat::Tsv, OutputFormat::Jsonl] {
            let streamed = stream(format, &sets);
            // `emit` prints buffered text with one trailing newline.
            let buffered = format!("{}\n", render(format, &sets));
            assert_eq!(streamed, buffered, "{format:?}");
        }
        assert!(StreamWriter::new(OutputFormat::Table, Vec::new()).is_none());
        assert!(StreamWriter::new(OutputFormat::Json, Vec::new()).is_none());
    }

    #[test]
    fn md_escapes_pipes() {
        let set = ResultSet {
            columns: vec![ResultColumn {
                name: "x".into(),
                data_type: "text".into(),
                nullable: true,
            }],
            rows: vec![vec![CellValue::String("a|b".into())]],
            rows_affected: None,
            truncated: false,
        };
        let text = render(OutputFormat::Md, &[set]);
        assert!(text.contains("a\\|b"));
        assert!(text.starts_with('|'));
    }

    #[test]
    fn multiple_result_sets_are_separated() {
        let text = render(OutputFormat::Table, &[sample_set(), sample_set()]);
        assert!(text.matches("(2 rows)").count() >= 2);
    }

    #[test]
    fn truncated_flag_rendered() {
        let mut set = sample_set();
        set.truncated = true;
        let text = render(OutputFormat::Table, &[set]);
        assert!(text.contains("(truncated at --limit)"));
    }

    #[test]
    #[ignore]
    fn bench_cli_stream_writer() {
        use std::hint::black_box;
        use std::io::BufWriter;
        use std::time::Instant;

        const ROW_COUNT: usize = 100_000;
        const RUNS: usize = 5;

        let mut seed = 0xB5_0005_u64;
        let mut next_u64 = || -> u64 {
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let mut columns = Vec::with_capacity(15);
        for i in 0..4 {
            columns.push(ResultColumn {
                name: format!("int_{i}"),
                data_type: "BIGINT".into(),
                nullable: false,
            });
        }
        for i in 0..3 {
            columns.push(ResultColumn {
                name: format!("flt_{i}"),
                data_type: "FLOAT".into(),
                nullable: false,
            });
        }
        for i in 0..6 {
            columns.push(ResultColumn {
                name: format!("str_{i}"),
                data_type: "NVARCHAR(200)".into(),
                nullable: false,
            });
        }
        for i in 0..2 {
            columns.push(ResultColumn {
                name: format!("nil_{i}"),
                data_type: "NVARCHAR(50)".into(),
                nullable: true,
            });
        }

        let mut rows = Vec::with_capacity(ROW_COUNT);
        for r in 0..ROW_COUNT {
            let mut row = Vec::with_capacity(15);
            for _ in 0..4 {
                row.push(CellValue::I64((next_u64() % 2_000_000) as i64 - 1_000_000));
            }
            for _ in 0..3 {
                let whole = (next_u64() % 100_000) as f64 - 50_000.0;
                let frac = (next_u64() % 10_000) as f64 / 10_000.0;
                row.push(CellValue::F64(whole + frac));
            }
            for c in 0..6 {
                let roll = next_u64() % 100;
                let id = next_u64() % 100_000;
                let text = match roll {
                    0..=4 => format!("item_{id}, \"quoted\" value, r{r}c{c}"),
                    5..=8 => format!("line1_{id}\nline2_r{r}_c{c}"),
                    9..=11 => format!("tag <a&b> 'single' {id}"),
                    12..=14 => format!("=SUM(A1:B2)+{id}"),
                    _ => format!("record_{id}_r{r}_c{c}"),
                };
                row.push(CellValue::String(text));
            }
            for _ in 0..2 {
                row.push(CellValue::Null);
            }
            rows.push(row);
        }

        let cases = [
            ("b5_cli_stream_csv", OutputFormat::Csv),
            ("b5_cli_stream_tsv", OutputFormat::Tsv),
            ("b5_cli_stream_jsonl", OutputFormat::Jsonl),
        ];

        for (name, format) in cases {
            let mut times = Vec::with_capacity(RUNS);
            let mut bytes_len = 0usize;
            for _ in 0..RUNS {
                let start = Instant::now();
                let mut sink = BufWriter::new(Vec::new());
                let mut writer = StreamWriter::new(format, &mut sink).expect("streamable");
                writer.begin_set(0, &columns).expect("begin_set");
                for row in &rows {
                    writer.row(0, row).expect("row");
                }
                writer.end_set(false).expect("end_set");
                writer.finish().expect("finish");
                let bytes = sink.into_inner().expect("buf inner");
                let bytes = black_box(bytes);
                let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
                bytes_len = bytes.len();
                drop(bytes);
                times.push(elapsed_ms);
            }
            times.sort_by(f64::total_cmp);
            let median_ms = times[times.len() / 2];
            let min_ms = times[0];
            let max_ms = times[times.len() - 1];
            let rows_per_sec = ROW_COUNT as f64 / (median_ms / 1_000.0);
            let mib_per_sec = (bytes_len as f64 / (1024.0 * 1024.0)) / (median_ms / 1_000.0);
            println!(
                "BENCH {name}: {median_ms:.2} ms (min={min_ms:.2}ms, max={max_ms:.2}ms, runs={RUNS}, rows={ROW_COUNT}, {rows_per_sec:.0} rows/s, {bytes_len} bytes, {mib_per_sec:.1} MiB/s)"
            );
        }
    }
}
