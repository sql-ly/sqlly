//! Reads a file of any supported kind as raw rows, without holding it in
//! memory, and says how it decided to read it.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use calamine::{Data, Reader as _, Sheets, open_workbook_auto};
use encoding_rs::{Encoding, UTF_8};
use serde::{Deserialize, Serialize};
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, DisplayMessage, SecretProvider, SecretRef,
};
use tokio_util::sync::CancellationToken;

use super::delimited::{self, Lines, Reader, Record};
use super::json::{self, Columns, Lists, Scanner};
use super::values::serial_date;
use super::{Cell, FORMULA_WITHOUT_RESULT, ImportError, Reason, Stage, encoding, say};
use crate::query::{DefaultQueryExecutor, QueryEvent, QueryExecutor};

const SAMPLE_BYTES: u64 = 1024 * 1024;
const PREVIEW_ROWS: usize = 200;
const STAGE_BATCH: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Delimited,
    Excel,
    Json,
    JsonLines,
    Parquet,
}

impl FileKind {
    /// Whether the format itself tells text from numbers, so a quoted `42`
    /// is text and not a number.
    pub fn tells_text_from_numbers(self) -> bool {
        matches!(self, Self::Json | Self::JsonLines | Self::Parquet)
    }
}

/// How to read a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Format {
    pub kind: FileKind,
    /// Only for delimited files and JSON Lines.
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub delimiter: Option<char>,
    #[serde(default)]
    pub has_header: bool,
    /// Lines, or sheet rows, above the table.
    #[serde(default)]
    pub skip_rows: u32,
    #[serde(default)]
    pub sheet: Option<String>,
}

/// What a person fixed. Everything else is detected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    pub encoding: Option<String>,
    pub delimiter: Option<char>,
    pub has_header: Option<bool>,
    pub skip_rows: Option<u32>,
    pub sheet: Option<String>,
}

impl Overrides {
    pub fn from_format(format: &Format) -> Self {
        Self {
            encoding: format.encoding.clone(),
            delimiter: format.delimiter,
            has_header: Some(format.has_header),
            skip_rows: Some(format.skip_rows),
            sheet: format.sheet.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Inspection {
    pub format: Format,
    pub sheets: Vec<String>,
    /// Columns seen so far. A JSON file may add more further down.
    pub columns: Vec<String>,
    pub preview: Vec<RawRow>,
    pub evidence: Vec<DisplayMessage>,
    /// Part of this is a guess to look at before going on.
    pub unsure: bool,
    /// The workbook counts dates from 1904.
    pub epoch_1904: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawRow {
    /// 1-based line, sheet row or item of the file.
    pub line: u64,
    pub cells: Vec<Cell>,
    pub fault: Option<Reason>,
}

type RowSink<'a> = dyn FnMut(RawRow) -> Result<(), ImportError> + 'a;

fn cannot_open(path: &Path, error: impl std::fmt::Display) -> ImportError {
    let name = path.file_name().unwrap_or(path.as_os_str());
    ImportError(say(
        "workbench.staged_import.error.open",
        "{file} could not be read: {detail}",
        &[("file", &name.to_string_lossy()), ("detail", &error)],
    ))
}

/// The file is opened more than once, which a pipe does not survive.
fn refuse_pipe(path: &Path) -> Result<(), ImportError> {
    let found = std::fs::metadata(path).map_err(|e| cannot_open(path, e))?;
    if !found.is_file() {
        return Err(cannot_open(path, "it is not a regular file"));
    }
    Ok(())
}

/// What changes when somebody writes to the file.
fn version(path: &Path) -> Result<(u64, Option<std::time::SystemTime>), ImportError> {
    let found = std::fs::metadata(path).map_err(|e| cannot_open(path, e))?;
    Ok((found.len(), found.modified().ok()))
}

fn read_sample(path: &Path) -> Result<(Vec<u8>, bool), ImportError> {
    let file = File::open(path).map_err(|e| cannot_open(path, e))?;
    let size = file.metadata().map_err(|e| cannot_open(path, e))?.len();
    let mut sample = Vec::new();
    file.take(SAMPLE_BYTES)
        .read_to_end(&mut sample)
        .map_err(|e| cannot_open(path, e))?;
    let whole = sample.len() as u64 >= size;
    Ok((sample, whole))
}

/// The kind of a file, from its content first and its name second.
fn kind_of(path: &Path, sample: &[u8]) -> FileKind {
    if sample.starts_with(b"PAR1") {
        return FileKind::Parquet;
    }
    if sample.starts_with(b"PK\x03\x04") || sample.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        return FileKind::Excel;
    }
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "jsonl" | "ndjson" => return FileKind::JsonLines,
        "csv" | "tsv" | "tab" | "psv" => return FileKind::Delimited,
        _ => {}
    }
    let text = String::from_utf8_lossy(sample);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if json::looks_like_lines(text) {
        FileKind::JsonLines
    } else if extension == "json"
        || text.starts_with('{')
        || text
            .strip_prefix('[')
            .is_some_and(|rest| rest.trim_start().starts_with('{'))
    {
        FileKind::Json
    } else {
        FileKind::Delimited
    }
}

/// Look at the start of a file and decide how to read it, with the evidence.
/// Blocking. A Parquet file needs a tokio runtime around the call.
pub fn inspect(path: &Path, overrides: &Overrides) -> Result<Inspection, ImportError> {
    refuse_pipe(path)?;
    let (sample, whole) = read_sample(path)?;
    if sample.is_empty() {
        return Err(ImportError(say(
            "workbench.staged_import.error.empty_file",
            "The file is empty.",
            &[],
        )));
    }
    let kind = kind_of(path, &sample);
    let mut format = Format {
        kind,
        encoding: None,
        delimiter: None,
        has_header: false,
        skip_rows: 0,
        sheet: None,
    };
    let mut evidence = Vec::new();
    let mut unsure = false;
    let mut sheets = Vec::new();
    let mut epoch_1904 = false;
    match kind {
        FileKind::Delimited | FileKind::JsonLines => {
            let (chosen, bom) = match overrides.encoding.as_deref() {
                Some(name) => {
                    let chosen = named_encoding(name)?;
                    (chosen, encoding::bom_length(&sample, chosen))
                }
                None => {
                    let found = encoding::detect(&sample, whole);
                    evidence.push(found.evidence);
                    (found.encoding, found.bom)
                }
            };
            format.encoding = Some(chosen.name().to_string());
            if kind == FileKind::JsonLines {
                evidence.push(say(
                    "workbench.staged_import.evidence.json_lines",
                    "JSON Lines: one object on each line.",
                    &[],
                ));
            } else {
                let layout = delimited::detect_layout(
                    &sample[bom..],
                    whole,
                    chosen,
                    overrides.delimiter,
                    overrides.skip_rows,
                )?;
                format.delimiter = Some(layout.delimiter);
                format.skip_rows = layout.skip_lines;
                format.has_header = overrides.has_header.unwrap_or(layout.has_header);
                evidence.extend(layout.evidence);
                unsure = layout.unsure;
            }
        }
        FileKind::Json => evidence.push(say(
            "workbench.staged_import.evidence.json",
            "JSON: a list of objects. Each object is a row.",
            &[],
        )),
        FileKind::Parquet => evidence.push(say(
            "workbench.staged_import.evidence.parquet",
            "Parquet: the file names its own columns.",
            &[],
        )),
        FileKind::Excel => {
            let mut workbook = open_workbook_auto(path).map_err(|e| cannot_open(path, e))?;
            sheets = workbook.sheet_names();
            epoch_1904 = match &workbook {
                Sheets::Xls(book) => book.has_1904_epoch(),
                Sheets::Xlsx(book) => book.has_1904_epoch(),
                Sheets::Xlsb(book) => book.has_1904_epoch(),
                Sheets::Ods(_) => false,
            };
            let sheet = overrides
                .sheet
                .clone()
                .or_else(|| sheets.first().cloned())
                .ok_or_else(|| cannot_open(path, "it has no sheets"))?;
            let merged = merged_ends(&mut workbook, &sheet);
            drop(workbook);
            evidence.push(say(
                "workbench.staged_import.evidence.sheet",
                "Excel: sheet {sheet}, one of {count}.",
                &[("sheet", &sheet), ("count", &sheets.len())],
            ));
            if epoch_1904 {
                evidence.push(say(
                    "workbench.staged_import.evidence.epoch_1904",
                    "This workbook counts its dates from 1904.",
                    &[],
                ));
            }
            unsure = sheets.len() > 1 && overrides.sheet.is_none();
            format.sheet = Some(sheet);
            let (rows, _) = preview(path, &format, whole)?;
            let records: Vec<Record> = rows
                .into_iter()
                .map(|row| Record {
                    line: row.line,
                    cells: row.cells,
                    fault: row.fault,
                })
                .collect();
            let mut skipped = overrides.skip_rows.unwrap_or(0);
            if overrides.skip_rows.is_none()
                && let Some((line, why)) = delimited::lines_before(&records)
            {
                skipped = line;
                evidence.push(why);
                unsure = true;
            }
            let table: Vec<Record> = records
                .into_iter()
                .filter(|record| record.line > u64::from(skipped))
                .collect();
            let (has_header, why, sure) = delimited::detect_header(&table);
            evidence.push(why);
            unsure |= !sure;
            format.skip_rows = skipped;
            format.has_header = overrides.has_header.unwrap_or(has_header);
            let merged = merged.iter().filter(|end| **end >= skipped).count();
            if merged > 0 {
                evidence.push(say(
                    "workbench.staged_import.evidence.merged_cells",
                    "The sheet has merged cells: {count}. Only the first cell of each holds the value, and the others are read as NULL.",
                    &[("count", &merged)],
                ));
                unsure = true;
            }
        }
    }
    let (preview, columns) = preview(path, &format, whole)?;
    evidence.extend(columns.lists.as_ref().and_then(Lists::message));
    Ok(Inspection {
        format,
        sheets,
        columns: columns.names,
        preview,
        evidence,
        unsure,
        epoch_1904,
    })
}

/// The last row, from 0, of every group of merged cells. Empty for .ods, which
/// does not say.
fn merged_ends<RS: Read + Seek>(workbook: &mut Sheets<RS>, sheet: &str) -> Vec<u32> {
    let found = match workbook {
        Sheets::Xls(book) => book.merge_cells_by_sheet_name(sheet).ok(),
        Sheets::Xlsx(book) => book.merge_cells_by_sheet_name(sheet).ok(),
        Sheets::Xlsb(book) => book.merge_cells_by_sheet_name(sheet).ok(),
        Sheets::Ods(_) => None,
    };
    found
        .unwrap_or_default()
        .into_iter()
        .map(|cells| cells.end.0)
        .collect()
}

fn named_encoding(name: &str) -> Result<&'static Encoding, ImportError> {
    encoding::by_name(name).ok_or_else(|| {
        ImportError(say(
            "workbench.staged_import.error.unknown_encoding",
            "There is no text encoding named {name}.",
            &[("name", &name)],
        ))
    })
}

/// `small` files are read to the end, to name the lists that are left out.
fn preview(
    path: &Path,
    format: &Format,
    small: bool,
) -> Result<(Vec<RawRow>, Columns), ImportError> {
    let mut rows = Vec::new();
    let mut columns = Columns::new(small);
    let stop = CancellationToken::new();
    let result = read_rows(path, format, &mut columns, &stop, &mut |row| {
        rows.push(row);
        if rows.len() >= PREVIEW_ROWS {
            stop.cancel();
        }
        Ok(())
    });
    match result {
        Err(error) if !stop.is_cancelled() => Err(error),
        _ => Ok((rows, columns)),
    }
}

/// Read the whole file into `stage`. Blocking. Rows go to disk in batches,
/// so the size of the file does not matter.
pub fn stage_file(
    path: &Path,
    format: &Format,
    stage: &mut Stage,
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(u64),
) -> Result<(), ImportError> {
    refuse_pipe(path)?;
    let before = version(path)?;
    let mut columns = Columns::new(true);
    let mut batch = Vec::with_capacity(STAGE_BATCH);
    let mut total = 0u64;
    read_rows(path, format, &mut columns, cancel, &mut |row| {
        batch.push(row);
        if batch.len() >= STAGE_BATCH {
            stage.add_rows(&batch)?;
            total += batch.len() as u64;
            batch.clear();
            progress(total);
        }
        Ok(())
    })?;
    stage.add_rows(&batch)?;
    if version(path)? != before {
        return Err(ImportError(say(
            "workbench.staged_import.error.file_changed",
            "The file changed while it was read. Try again when nothing writes to it.",
            &[],
        )));
    }
    progress(total + batch.len() as u64);
    stage.set_lists(&columns.lists.unwrap_or_default())?;
    stage.finish_read(&columns.names)
}

/// Every row after the header, in file order. `columns` fills as it goes.
fn read_rows(
    path: &Path,
    format: &Format,
    columns: &mut Columns,
    cancel: &CancellationToken,
    row: &mut RowSink<'_>,
) -> Result<(), ImportError> {
    match format.kind {
        FileKind::Delimited => read_delimited(path, format, columns, cancel, row),
        FileKind::JsonLines => read_json_lines(path, format, columns, cancel, row),
        FileKind::Json => read_json(path, columns, cancel, row),
        FileKind::Excel => read_excel(path, format, columns, cancel, row),
        FileKind::Parquet => read_parquet(path, columns, cancel, row),
    }
}

fn go_on(cancel: &CancellationToken) -> Result<(), ImportError> {
    if cancel.is_cancelled() {
        Err(ImportError::cancelled())
    } else {
        Ok(())
    }
}

/// Open a text file after its byte order mark.
fn open_text(path: &Path, encoding: &'static Encoding) -> Result<BufReader<File>, ImportError> {
    let mut file = File::open(path).map_err(|e| cannot_open(path, e))?;
    let mut start = Vec::new();
    (&mut file).take(4).read_to_end(&mut start)?;
    file.seek(SeekFrom::Start(
        encoding::bom_length(&start, encoding) as u64
    ))?;
    Ok(BufReader::with_capacity(256 * 1024, file))
}

fn read_delimited(
    path: &Path,
    format: &Format,
    columns: &mut Columns,
    cancel: &CancellationToken,
    row: &mut RowSink<'_>,
) -> Result<(), ImportError> {
    let encoding = named_encoding(format.encoding.as_deref().unwrap_or("UTF-8"))?;
    let delimiter = format.delimiter.unwrap_or(',');
    // The usual width of a row, from the start of the file.
    let (sample, whole) = read_sample(path)?;
    let bom = encoding::bom_length(&sample, encoding);
    let sample = &sample[bom..];
    let records = delimited::sample_records(
        sample,
        whole,
        encoding,
        delimiter,
        format.skip_rows,
        PREVIEW_ROWS,
    )?;
    let (_, common) = delimited::common_width(&records);

    let mut reader = Reader::new(
        open_text(path, encoding)?,
        encoding,
        delimiter,
        delimited::cr_only(sample),
    );
    reader.skip_lines(format.skip_rows)?;
    let header = if format.has_header {
        reader.next_record()?.map(|r| r.cells).unwrap_or_default()
    } else {
        Vec::new()
    };
    let width = header.len().max(common);
    name_columns(columns, &header, width);
    while let Some(mut record) = reader.next_record()? {
        go_on(cancel)?;
        delimited::fit(&mut record, width);
        row(RawRow {
            line: record.line,
            cells: record.cells,
            fault: record.fault,
        })?;
    }
    Ok(())
}

/// Give `width` columns distinct names: the header's, or `Column 3`.
fn name_columns(columns: &mut Columns, header: &[Cell], width: usize) {
    while columns.names.len() < width {
        let at = columns.names.len();
        let base = header
            .get(at)
            .and_then(Cell::shown)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or_else(|| format!("Column {}", at + 1), str::to_string);
        let taken = |name: &str| {
            columns
                .names
                .iter()
                .any(|known| known.to_lowercase() == name.to_lowercase())
        };
        let mut name = base.clone();
        let mut n = 2;
        while taken(&name) {
            name = format!("{base} {n}");
            n += 1;
        }
        columns.position(&name);
    }
}

fn read_json_lines(
    path: &Path,
    format: &Format,
    columns: &mut Columns,
    cancel: &CancellationToken,
    row: &mut RowSink<'_>,
) -> Result<(), ImportError> {
    let encoding = named_encoding(format.encoding.as_deref().unwrap_or("UTF-8"))?;
    let mut lines = Lines::new(open_text(path, encoding)?, encoding, false);
    while let Some(line) = lines.next()? {
        go_on(cancel)?;
        if line.text.trim().is_empty() {
            continue;
        }
        let (cells, fault) = json::read_line(&line.text, columns);
        row(RawRow {
            line: line.number,
            cells,
            fault: fault.or(line.fault),
        })?;
    }
    Ok(())
}

fn read_json(
    path: &Path,
    columns: &mut Columns,
    cancel: &CancellationToken,
    row: &mut RowSink<'_>,
) -> Result<(), ImportError> {
    let mut input = open_text(path, UTF_8)?;
    if input
        .fill_buf()?
        .iter()
        .take(4)
        .any(|byte| matches!(byte, 0 | 0xFE | 0xFF))
    {
        return Err(ImportError(say(
            "workbench.staged_import.error.json_not_utf8",
            "This JSON file is not UTF-8. Save it as UTF-8 and try again.",
            &[],
        )));
    }
    let mut scanner = Scanner::new(input);
    scanner.cancel = Some(cancel.clone());
    scanner.table(columns, &mut |line, cells, fault| {
        go_on(cancel)?;
        row(RawRow { line, cells, fault })
    })
}

fn sheet_cell(value: Data, epoch_1904: bool) -> Cell {
    match value {
        Data::Empty => Cell::Null,
        Data::String(text) => Cell::Text(text.trim_end_matches('\r').to_string()),
        Data::Int(n) => Cell::Text(n.to_string()),
        Data::Float(n) => Cell::Text(n.to_string()),
        Data::Bool(b) => Cell::Text(b.to_string()),
        Data::DateTime(at) => {
            let serial = at.as_f64();
            if at.is_duration() || (0.0..1.0).contains(&serial) {
                return Cell::Text(clock_text(serial));
            }
            match serial_date(serial, epoch_1904) {
                Some(at) => Cell::Date(at.format("%Y-%m-%dT%H:%M:%S%.f").to_string()),
                // The leap day of 1900 that Excel has and the calendar lacks.
                None if serial.floor() == 60.0 => Cell::Text("1900-02-29".to_string()),
                None => Cell::Text(serial.to_string()),
            }
        }
        Data::DateTimeIso(text) | Data::DurationIso(text) => Cell::Text(text),
        Data::Error(error) => Cell::Error(error.to_string()),
    }
}

/// A part of a day, or a number of days, as `HH:MM:SS`.
fn clock_text(days: f64) -> String {
    let millis = (days.abs() * 86_400_000.0).round() as u64;
    let seconds = millis / 1000;
    let sign = if days < 0.0 { "-" } else { "" };
    let fraction = match millis % 1000 {
        0 => String::new(),
        millis => format!(".{millis:03}"),
    };
    format!(
        "{sign}{:02}:{:02}:{:02}{fraction}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

/// Collects sheet cells into rows.
struct SheetRows<'a, 'b> {
    skip: u32,
    wants_header: bool,
    epoch_1904: bool,
    columns: &'a mut Columns,
    cancel: &'a CancellationToken,
    sink: &'a mut RowSink<'b>,
    row: u32,
    cells: Vec<Cell>,
}

impl SheetRows<'_, '_> {
    /// `row` and `column` count from 0.
    fn cell(&mut self, row: u32, column: u32, value: Data) -> Result<(), ImportError> {
        self.put(row, column, sheet_cell(value, self.epoch_1904))
    }

    fn put(&mut self, row: u32, column: u32, cell: Cell) -> Result<(), ImportError> {
        if row != self.row {
            self.flush()?;
            self.row = row;
        }
        let column = column as usize;
        if cell == Cell::Null || cell == Cell::Text(String::new()) {
            return Ok(());
        }
        if self.cells.len() <= column {
            self.cells.resize(column + 1, Cell::Null);
        }
        self.cells[column] = cell;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ImportError> {
        go_on(self.cancel)?;
        let cells = std::mem::take(&mut self.cells);
        if cells.is_empty() || self.row < self.skip {
            return Ok(());
        }
        if std::mem::take(&mut self.wants_header) {
            name_columns(self.columns, &cells, cells.len());
            return Ok(());
        }
        name_columns(self.columns, &[], cells.len());
        (self.sink)(RawRow {
            line: u64::from(self.row) + 1,
            cells,
            fault: None,
        })
    }
}

fn read_excel(
    path: &Path,
    format: &Format,
    columns: &mut Columns,
    cancel: &CancellationToken,
    sink: &mut RowSink<'_>,
) -> Result<(), ImportError> {
    let mut workbook = open_workbook_auto(path).map_err(|e| cannot_open(path, e))?;
    let sheet = match &format.sheet {
        Some(sheet) => sheet.clone(),
        None => workbook
            .sheet_names()
            .into_iter()
            .next()
            .ok_or_else(|| cannot_open(path, "it has no sheets"))?,
    };
    let epoch_1904 = match &workbook {
        Sheets::Xls(book) => book.has_1904_epoch(),
        Sheets::Xlsx(book) => book.has_1904_epoch(),
        Sheets::Xlsb(book) => book.has_1904_epoch(),
        Sheets::Ods(_) => false,
    };
    let mut rows = SheetRows {
        skip: format.skip_rows,
        wants_header: format.has_header,
        epoch_1904,
        columns,
        cancel,
        sink,
        row: 0,
        cells: Vec::new(),
    };
    match &mut workbook {
        Sheets::Xlsx(book) => {
            let mut reader = book
                .worksheet_cells_reader(&sheet)
                .map_err(|e| cannot_open(path, e))?;
            while let Some(cell) = reader
                .next_cell_with_formula_metadata()
                .map_err(|e| cannot_open(path, e))?
            {
                let (row, column) = cell.pos;
                match Data::from(cell.value) {
                    // Written by a program that does not calculate.
                    Data::Empty if cell.formula.is_some() => {
                        rows.put(row, column, Cell::Error(FORMULA_WITHOUT_RESULT.into()))?;
                    }
                    value => rows.cell(row, column, value)?,
                }
            }
        }
        Sheets::Xlsb(book) => {
            let mut reader = book
                .worksheet_cells_reader(&sheet)
                .map_err(|e| cannot_open(path, e))?;
            while let Some(cell) = reader.next_cell().map_err(|e| cannot_open(path, e))? {
                let (row, column) = cell.get_position();
                rows.cell(row, column, Data::from(cell.get_value().clone()))?;
            }
        }
        // These two formats are read whole: .xls holds at most 65,536 rows.
        Sheets::Xls(_) | Sheets::Ods(_) => {
            let range = workbook
                .worksheet_range(&sheet)
                .map_err(|e| cannot_open(path, e))?;
            let (top, left) = range.start().unwrap_or((0, 0));
            for (r, values) in range.rows().enumerate() {
                for (c, value) in values.iter().enumerate() {
                    let row = top + u32::try_from(r).unwrap_or(u32::MAX - top);
                    let column = left + u32::try_from(c).unwrap_or(0);
                    rows.cell(row, column, value.clone())?;
                }
            }
        }
    }
    rows.flush()
}

fn read_parquet(
    path: &Path,
    columns: &mut Columns,
    cancel: &CancellationToken,
    row: &mut RowSink<'_>,
) -> Result<(), ImportError> {
    let text = path
        .to_str()
        .ok_or_else(|| cannot_open(path, "its name is not Unicode"))?;
    // DuckDB would read these as a pattern that can match other files.
    if text.contains(['*', '?', '[']) {
        return Err(cannot_open(path, "rename it without *, ? or ["));
    }
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|error| ImportError::raw(error.to_string()))?;
    let mut profile = ConnectionProfile::sql_login(
        "parquet",
        ":memory:",
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::DuckDb;
    // A folder named `year=2024` must not add a column the file does not have.
    let sql = format!(
        "SELECT * FROM read_parquet('{}', hive_partitioning = false)",
        text.replace('\'', "''")
    );
    let executor = DefaultQueryExecutor::new();
    let mut handle = runtime
        .block_on(executor.execute_full_values(&profile, None, &sql, 1000))
        .map_err(|error| cannot_open(path, error))?;
    let mut is_text = Vec::new();
    let mut line = 0u64;
    while let Some(event) = handle.events.blocking_recv() {
        go_on(cancel)?;
        match event {
            QueryEvent::ResultSet { columns: found, .. } => {
                let header: Vec<Cell> = found.iter().map(|c| Cell::Text(c.name.clone())).collect();
                name_columns(columns, &header, header.len());
                is_text = found
                    .iter()
                    .map(|c| c.data_type.to_ascii_uppercase().contains("VARCHAR"))
                    .collect();
            }
            QueryEvent::Rows { rows, .. } => {
                for values in rows {
                    line += 1;
                    let cells = values
                        .into_iter()
                        .enumerate()
                        .map(|(i, value)| parquet_cell(value, is_text.get(i) == Some(&true)))
                        .collect();
                    row(RawRow {
                        line,
                        cells,
                        fault: None,
                    })?;
                }
            }
            QueryEvent::Error { message } => return Err(cannot_open(path, message)),
            QueryEvent::Completed { .. } => return Ok(()),
            QueryEvent::TruncatedCells { .. }
            | QueryEvent::SpillWindow { .. }
            | QueryEvent::SpillManifest { .. }
            | QueryEvent::Cancelled => break,
            _ => {}
        }
    }
    // No row may be missing without a word.
    Err(cannot_open(path, "reading stopped before the end"))
}

fn parquet_cell(value: CellValue, is_text: bool) -> Cell {
    match value {
        CellValue::Null => Cell::Null,
        CellValue::Bool(b) => Cell::Text(b.to_string()),
        CellValue::I64(n) => Cell::Text(n.to_string()),
        CellValue::F64(n) => Cell::Text(n.to_string()),
        CellValue::String(text) if is_text => Cell::Quoted(text),
        CellValue::String(text) => Cell::Text(text),
        CellValue::Bytes(bytes) => {
            use std::fmt::Write as _;
            let mut text = String::with_capacity(bytes.len() * 2 + 2);
            text.push_str("0x");
            for byte in bytes {
                let _ = write!(text, "{byte:02x}");
            }
            Cell::Quoted(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn file(name: &str, bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        File::create(&path).unwrap().write_all(bytes).unwrap();
        (dir, path)
    }

    #[test]
    fn content_beats_the_extension() {
        let kind = |name: &str, bytes: &[u8]| kind_of(Path::new(name), bytes);
        assert_eq!(kind("a.xlsx", b"PK\x03\x04"), FileKind::Excel);
        assert_eq!(kind("a.xls", b"id,name\n1,2\n"), FileKind::Delimited);
        assert_eq!(kind("a.csv", b"PAR1"), FileKind::Parquet);
        assert_eq!(kind("a.json", b"{\"a\":1}\n{\"a\":2}"), FileKind::JsonLines);
        assert_eq!(kind("a.json", b"[{\"a\":1}]"), FileKind::Json);
        assert_eq!(kind("a.csv", b"[a],b\n"), FileKind::Delimited);
        assert_eq!(kind("a.txt", b"a\tb\n"), FileKind::Delimited);
    }

    #[test]
    fn repeated_and_blank_headers_get_distinct_names() {
        let (_dir, path) = file("a.csv", b"id,Name,name,,\n1,a,b,c,d\n2,a,b,c,d\n");
        let found = inspect(&path, &Overrides::default()).unwrap();
        assert_eq!(
            found.columns,
            ["id", "Name", "name 2", "Column 4", "Column 5"]
        );
        assert_eq!(found.preview.len(), 2);
        assert_eq!(found.preview[0].line, 2);
        assert!(found.unsure);
    }

    #[test]
    fn a_marked_file_does_not_start_with_the_mark() {
        let (_dir, path) = file("a.csv", b"\xef\xbb\xbfid,qty\n1,2\n");
        let found = inspect(&path, &Overrides::default()).unwrap();
        assert_eq!(found.columns, ["id", "qty"]);
        assert_eq!(found.format.encoding.as_deref(), Some("UTF-8"));
    }

    #[test]
    fn a_chosen_header_and_delimiter_win() {
        let (_dir, path) = file("a.csv", b"a;b\nc;d\n");
        let found = inspect(
            &path,
            &Overrides {
                has_header: Some(false),
                delimiter: Some(';'),
                ..Overrides::default()
            },
        )
        .unwrap();
        assert_eq!(found.columns, ["Column 1", "Column 2"]);
        assert_eq!(found.preview.len(), 2);
    }

    #[test]
    fn json_columns_that_come_late_are_kept() {
        let (_dir, path) = file("a.jsonl", b"{\"a\":1}\n\nnope\n{\"b\":\"x\"}\n");
        let found = inspect(&path, &Overrides::default()).unwrap();
        assert_eq!(found.columns, ["a", "b"]);
        assert_eq!(found.preview.len(), 3);
        assert!(matches!(
            found.preview[1].fault,
            Some(Reason::NotJson { .. })
        ));
        assert_eq!(found.preview[2].line, 4);
    }

    #[test]
    fn a_staged_file_remembers_the_lists_it_leaves_out() {
        let mut text = String::from("{\"users\":[");
        for id in 0..PREVIEW_ROWS + 5 {
            text.push_str(&format!("{{\"id\":{id}}},\n"));
        }
        text.push_str("{\"id\":-1}],\"orders\":[{\"id\":7}]}");
        let (dir, path) = file("a.json", text.as_bytes());
        let found = inspect(&path, &Overrides::default()).unwrap();
        let mut stage = Stage::create(&dir.path().join("stage"), "a.json", &found.format).unwrap();
        let stop = CancellationToken::new();
        stage_file(&path, &found.format, &mut stage, &stop, &mut |_| {}).unwrap();
        let lists = stage.lists().unwrap();
        assert_eq!(lists.read, "users");
        assert_eq!(lists.left_out, ["orders"]);
    }

    #[test]
    fn an_empty_file_says_so() {
        let (_dir, path) = file("a.csv", b"");
        assert!(inspect(&path, &Overrides::default()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn what_is_not_a_regular_file_is_refused_before_it_is_read() {
        let error = inspect(Path::new("/dev/null"), &Overrides::default()).unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error}");
    }

    #[test]
    fn a_file_that_grows_while_it_is_read_is_refused() {
        let mut text = String::from("a,b\n");
        for i in 0..STAGE_BATCH + 1 {
            text.push_str(&format!("{i},x\n"));
        }
        let (dir, path) = file("a.csv", text.as_bytes());
        let format = inspect(&path, &Overrides::default()).unwrap().format;
        let mut stage = Stage::create(&dir.path().join("stage"), "a.csv", &format).unwrap();
        let mut grown = false;
        let result = stage_file(
            &path,
            &format,
            &mut stage,
            &CancellationToken::new(),
            &mut |_| {
                if !std::mem::replace(&mut grown, true) {
                    let mut file = File::options().append(true).open(&path).unwrap();
                    file.write_all(b"9,y\n").unwrap();
                }
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn sheet_dates_times_and_errors() {
        use calamine::{CellErrorType, ExcelDateTime, ExcelDateTimeType};
        let date = |n, kind| sheet_cell(Data::DateTime(ExcelDateTime::new(n, kind, false)), false);
        assert_eq!(
            date(45_000.5, ExcelDateTimeType::DateTime),
            Cell::Date("2023-03-15T12:00:00".into())
        );
        assert_eq!(
            date(0.25, ExcelDateTimeType::DateTime),
            Cell::Text("06:00:00".into())
        );
        assert_eq!(
            date(1.5, ExcelDateTimeType::TimeDelta),
            Cell::Text("36:00:00".into())
        );
        assert_eq!(
            date(0.5 / 86_400.0, ExcelDateTimeType::DateTime),
            Cell::Text("00:00:00.500".into())
        );
        assert_eq!(
            sheet_cell(Data::Error(CellErrorType::NA), false),
            Cell::Error("#N/A".into())
        );
        assert_eq!(
            sheet_cell(Data::Float(12.0), false),
            Cell::Text("12".into())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parquet_keeps_text_digits_and_nulls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("it's.parquet");
        let sql = format!(
            "COPY (SELECT * FROM (VALUES (1, '007', 1.50::DECIMAL(9,2)), (2, NULL, NULL)) t(id, code, price)) TO '{}' (FORMAT PARQUET)",
            path.to_str().unwrap().replace('\'', "''")
        );
        let mut profile = ConnectionProfile::sql_login(
            "t",
            ":memory:",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::DuckDb;
        let mut handle = DefaultQueryExecutor::new()
            .execute_full_values(&profile, None, &sql, 10)
            .await
            .unwrap();
        while handle.events.recv().await.is_some() {}

        let found =
            tokio::task::spawn_blocking(move || inspect(&path, &Overrides::default()).unwrap())
                .await
                .unwrap();
        assert_eq!(found.columns, ["id", "code", "price"]);
        assert_eq!(found.preview[0].cells[1], Cell::Quoted("007".into()));
        assert_eq!(found.preview[0].cells[2], Cell::Text("1.50".into()));
        assert_eq!(found.preview[1].cells[1], Cell::Null);
    }
}
