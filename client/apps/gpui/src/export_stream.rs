//! Stream spill-backed and in-memory result exports row-by-row to disk.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use sqlly_core::{CellValue, DisplayMessage, ResultColumn, SpillReader};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use sqlly_services::query::QueryEvent;

use crate::background_tasks::TaskProgress;
use crate::export_options::{self, ExportOptions};
use crate::fs_safe::StagedFile;
use crate::preferences::ResultFormattingPreferences;
use crate::result_export::{
    JsonRowPlan, XmlRowPlan, escape_identifier_for, escape_multipart_identifier_for,
    precompute_column_float, precompute_column_numeric, sql_values_empty_rows_sql,
    unique_column_names, write_csv_field, write_csv_str, write_html_header, write_html_row,
    write_json_object, write_markdown_header, write_markdown_row, write_sql_literal_in_column,
    write_sqlly_export_header, write_sqlly_export_row, write_temp_table_ddl, write_tsv_field,
    write_tsv_str, write_xml_row,
};
use crate::results::{ExportFormat, ExportMasks, MaskedExport};
#[cfg(not(target_arch = "wasm32"))]
use crate::table_export::TableExportTarget;

pub const CANCELLED: &str = "cancelled";

pub const PAGE_ROWS: usize = 2_000;

/// 128 KiB output buffer so disk and gzip syscalls happen in large chunks.
const EXPORT_BUF_CAPACITY: usize = 128 * 1024;

/// Batch progress counter updates and cancellation checks every 1,024 rows.
const PROGRESS_BATCH: u64 = 1_024;

const INSERT_TABLE: &str = "Results";

/// Formats that can be written row by row without holding the set in memory.
pub fn is_streamable(format: ExportFormat) -> bool {
    matches!(
        format,
        ExportFormat::Csv
            | ExportFormat::Tsv
            | ExportFormat::Json
            | ExportFormat::JsonLines
            | ExportFormat::Markdown
            | ExportFormat::Html
            | ExportFormat::Xml
            | ExportFormat::Insert
            | ExportFormat::TempTable
            | ExportFormat::SqlValues
            | ExportFormat::SqllyExport
    )
}

pub trait RowWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()>;
    fn row(
        &mut self,
        out: &mut dyn Write,
        columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()>;
    fn end(&mut self, out: &mut dyn Write) -> std::io::Result<()>;
}

pub fn writer_for(
    format: ExportFormat,
    db: DatabaseType,
    opts: ExportOptions,
) -> Option<Box<dyn RowWriter + Send>> {
    match format {
        ExportFormat::Csv => Some(Box::new(CsvWriter::new(opts))),
        ExportFormat::Tsv => Some(Box::new(TsvWriter::new(opts))),
        ExportFormat::Json => Some(Box::new(JsonWriter::new())),
        ExportFormat::JsonLines => Some(Box::new(JsonLinesWriter::new())),
        ExportFormat::Markdown => Some(Box::new(MarkdownWriter::new(opts))),
        ExportFormat::Html => Some(Box::new(HtmlWriter::new(opts))),
        ExportFormat::Xml => Some(Box::new(XmlWriter::new())),
        ExportFormat::Insert => Some(Box::new(InsertWriter::new(db))),
        ExportFormat::TempTable => Some(Box::new(TempTableWriter::new(db))),
        ExportFormat::SqlValues => Some(Box::new(SqlValuesWriter::new(db))),
        ExportFormat::SqllyExport => Some(Box::new(SqllyExportWriter::new(db))),
        _ => None,
    }
}

pub fn gz_path(path: &Path, gzip: bool) -> PathBuf {
    export_options::gz_path(path, gzip)
}

struct TsvWriter {
    opts: ExportOptions,
    has_written_line: bool,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl TsvWriter {
    fn new(opts: ExportOptions) -> Self {
        Self {
            opts,
            has_written_line: false,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for TsvWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        if !self.opts.header_row {
            return Ok(());
        }
        self.buf.clear();
        for (i, c) in columns.iter().enumerate() {
            if i > 0 {
                self.buf.push('\t');
            }
            write_tsv_str(&mut self.buf, &c.name, true, &self.opts);
        }
        self.has_written_line = true;
        out.write_all(self.buf.as_bytes())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        _columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        self.buf.clear();
        if self.has_written_line {
            self.buf.push('\n');
        }
        self.has_written_line = true;
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                self.buf.push('\t');
            }
            write_tsv_field(
                &mut self.buf,
                cell,
                &self.opts,
                &mut self.itoa_buf,
                &mut self.ryu_buf,
            );
        }
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, _out: &mut dyn Write) -> std::io::Result<()> {
        Ok(())
    }
}

struct CsvWriter {
    opts: ExportOptions,
    has_written_line: bool,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl CsvWriter {
    fn new(opts: ExportOptions) -> Self {
        Self {
            opts,
            has_written_line: false,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for CsvWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        if !self.opts.header_row {
            return Ok(());
        }
        self.buf.clear();
        for (i, c) in columns.iter().enumerate() {
            if i > 0 {
                self.buf.push(',');
            }
            write_csv_str(&mut self.buf, &c.name, true, &self.opts);
        }
        self.has_written_line = true;
        out.write_all(self.buf.as_bytes())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        _columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        self.buf.clear();
        if self.has_written_line {
            self.buf.push('\n');
        }
        self.has_written_line = true;
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                self.buf.push(',');
            }
            write_csv_field(
                &mut self.buf,
                cell,
                &self.opts,
                &mut self.itoa_buf,
                &mut self.ryu_buf,
            );
        }
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, _out: &mut dyn Write) -> std::io::Result<()> {
        Ok(())
    }
}

struct JsonLinesWriter {
    first_row: bool,
    plan: Option<JsonRowPlan>,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl JsonLinesWriter {
    fn new() -> Self {
        Self {
            first_row: true,
            plan: None,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for JsonLinesWriter {
    fn begin(&mut self, _out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        self.plan = Some(JsonRowPlan::new(columns));
        Ok(())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        let plan = self.plan.get_or_insert_with(|| JsonRowPlan::new(columns));
        self.buf.clear();
        if !self.first_row {
            self.buf.push('\n');
        }
        self.first_row = false;
        write_json_object(
            &mut self.buf,
            plan,
            row,
            &mut self.itoa_buf,
            &mut self.ryu_buf,
        );
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, _out: &mut dyn Write) -> std::io::Result<()> {
        Ok(())
    }
}

struct JsonWriter {
    first_row: bool,
    plan: Option<JsonRowPlan>,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl JsonWriter {
    fn new() -> Self {
        Self {
            first_row: true,
            plan: None,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for JsonWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        self.plan = Some(JsonRowPlan::new(columns));
        out.write_all(b"[")
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        let plan = self.plan.get_or_insert_with(|| JsonRowPlan::new(columns));
        self.buf.clear();
        if !self.first_row {
            self.buf.push(',');
        }
        self.first_row = false;
        write_json_object(
            &mut self.buf,
            plan,
            row,
            &mut self.itoa_buf,
            &mut self.ryu_buf,
        );
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        out.write_all(b"]")
    }
}

struct MarkdownWriter {
    opts: ExportOptions,
    empty_columns: bool,
    has_written_line: bool,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl MarkdownWriter {
    fn new(opts: ExportOptions) -> Self {
        Self {
            opts,
            empty_columns: false,
            has_written_line: false,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for MarkdownWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        if columns.is_empty() {
            self.empty_columns = true;
            return Ok(());
        }
        if !self.opts.header_row {
            return Ok(());
        }
        self.buf.clear();
        write_markdown_header(&mut self.buf, columns);
        self.has_written_line = true;
        out.write_all(self.buf.as_bytes())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        _columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        if self.empty_columns {
            return Ok(());
        }
        self.buf.clear();
        if self.has_written_line {
            self.buf.push('\n');
        }
        self.has_written_line = true;
        write_markdown_row(
            &mut self.buf,
            row,
            &self.opts,
            &mut self.itoa_buf,
            &mut self.ryu_buf,
        );
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, _out: &mut dyn Write) -> std::io::Result<()> {
        Ok(())
    }
}

struct HtmlWriter {
    opts: ExportOptions,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl HtmlWriter {
    fn new(opts: ExportOptions) -> Self {
        Self {
            opts,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for HtmlWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        self.buf.clear();
        write_html_header(&mut self.buf, columns, &self.opts);
        out.write_all(self.buf.as_bytes())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        _columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        self.buf.clear();
        write_html_row(
            &mut self.buf,
            row,
            &self.opts,
            &mut self.itoa_buf,
            &mut self.ryu_buf,
        );
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        out.write_all(b"  </tbody>\n</table>")
    }
}

struct XmlWriter {
    plan: Option<XmlRowPlan>,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl XmlWriter {
    fn new() -> Self {
        Self {
            plan: None,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for XmlWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        self.plan = Some(XmlRowPlan::new(columns));
        out.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<results>\n")
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        let plan = self.plan.get_or_insert_with(|| XmlRowPlan::new(columns));
        self.buf.clear();
        write_xml_row(
            &mut self.buf,
            plan,
            row,
            &mut self.itoa_buf,
            &mut self.ryu_buf,
        );
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        out.write_all(b"</results>")
    }
}

struct InsertWriter {
    db: DatabaseType,
    col_count: usize,
    is_numeric: Vec<bool>,
    is_float: Vec<bool>,
    header_line: String,
    has_row: bool,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl InsertWriter {
    fn new(db: DatabaseType) -> Self {
        Self {
            db,
            col_count: 0,
            is_numeric: Vec::new(),
            is_float: Vec::new(),
            header_line: String::new(),
            has_row: false,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }

    fn init_columns(&mut self, columns: &[ResultColumn]) {
        let names = unique_column_names(columns);
        self.col_count = names.len();
        self.is_numeric = precompute_column_numeric(columns);
        self.is_float = precompute_column_float(columns);
        self.header_line.clear();
        if names.is_empty() {
            return;
        }
        let table_escaped = escape_multipart_identifier_for(self.db, INSERT_TABLE);
        self.header_line.push_str("INSERT INTO ");
        self.header_line.push_str(&table_escaped);
        self.header_line.push_str(" (");
        for (i, n) in names.iter().enumerate() {
            if i > 0 {
                self.header_line.push_str(", ");
            }
            self.header_line
                .push_str(&escape_identifier_for(self.db, n));
        }
        self.header_line.push_str(")\nVALUES");
    }
}

impl RowWriter for InsertWriter {
    fn begin(&mut self, _out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        self.init_columns(columns);
        Ok(())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        if self.col_count == 0 && !columns.is_empty() {
            self.init_columns(columns);
        }
        if self.col_count == 0 {
            return Ok(());
        }
        self.buf.clear();
        if !self.has_row {
            self.buf.push_str(&self.header_line);
            self.buf.push_str("\n    (");
            self.has_row = true;
        } else {
            self.buf.push_str(",\n    (");
        }
        for ci in 0..self.col_count {
            if ci > 0 {
                self.buf.push_str(", ");
            }
            write_sql_literal_in_column(
                &mut self.buf,
                self.db,
                self.is_numeric.get(ci).copied().unwrap_or(false),
                self.is_float.get(ci).copied().unwrap_or(false),
                row.get(ci).unwrap_or(&CellValue::Null),
                &mut self.itoa_buf,
                &mut self.ryu_buf,
            );
        }
        self.buf.push(')');
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        if self.has_row {
            out.write_all(b";")?;
        }
        Ok(())
    }
}

struct TempTableWriter {
    db: DatabaseType,
    col_count: usize,
    is_numeric: Vec<bool>,
    is_float: Vec<bool>,
    insert_header: String,
    has_row: bool,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl TempTableWriter {
    fn new(db: DatabaseType) -> Self {
        Self {
            db,
            col_count: 0,
            is_numeric: Vec::new(),
            is_float: Vec::new(),
            insert_header: String::new(),
            has_row: false,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for TempTableWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        self.buf.clear();
        let (table_ref, names, col_list) =
            write_temp_table_ddl(&mut self.buf, self.db, columns, INSERT_TABLE);
        self.col_count = names.len();
        self.is_numeric = precompute_column_numeric(columns);
        self.is_float = precompute_column_float(columns);
        self.insert_header.clear();
        self.insert_header.push_str("\n\nINSERT INTO ");
        self.insert_header.push_str(&table_ref);
        self.insert_header.push_str(" (");
        self.insert_header.push_str(&col_list);
        self.insert_header.push_str(")\nVALUES");
        out.write_all(self.buf.as_bytes())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        _columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        self.buf.clear();
        if !self.has_row {
            self.buf.push_str(&self.insert_header);
            self.buf.push_str("\n    (");
            self.has_row = true;
        } else {
            self.buf.push_str(",\n    (");
        }
        for ci in 0..self.col_count {
            if ci > 0 {
                self.buf.push_str(", ");
            }
            write_sql_literal_in_column(
                &mut self.buf,
                self.db,
                self.is_numeric.get(ci).copied().unwrap_or(false),
                self.is_float.get(ci).copied().unwrap_or(false),
                row.get(ci).unwrap_or(&CellValue::Null),
                &mut self.itoa_buf,
                &mut self.ryu_buf,
            );
        }
        self.buf.push(')');
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        if self.has_row {
            out.write_all(b";")
        } else {
            out.write_all(b"\n\n-- No rows returned.")
        }
    }
}

struct SqlValuesWriter {
    db: DatabaseType,
    empty_columns: bool,
    values_alias_supported: bool,
    escaped_cols_list: Vec<String>,
    escaped_cols: String,
    empty_rows_sql: String,
    alias_escaped: String,
    is_numeric: Vec<bool>,
    is_float: Vec<bool>,
    has_row: bool,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl SqlValuesWriter {
    fn new(db: DatabaseType) -> Self {
        Self {
            db,
            empty_columns: false,
            values_alias_supported: matches!(
                db.connection_kind(),
                ConnectionKind::Tds | ConnectionKind::PostgresWire
            ),
            escaped_cols_list: Vec::new(),
            escaped_cols: String::new(),
            empty_rows_sql: String::new(),
            alias_escaped: escape_identifier_for(db, INSERT_TABLE),
            is_numeric: Vec::new(),
            is_float: Vec::new(),
            has_row: false,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for SqlValuesWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        let names = unique_column_names(columns);
        if names.is_empty() {
            self.empty_columns = true;
            return out.write_all(b"SELECT 1 WHERE 1 = 0;");
        }
        self.escaped_cols_list = names
            .iter()
            .map(|n| escape_identifier_for(self.db, n))
            .collect();
        self.escaped_cols = self.escaped_cols_list.join(", ");
        self.empty_rows_sql =
            sql_values_empty_rows_sql(self.db, columns, &names, &self.escaped_cols_list);
        self.is_numeric = precompute_column_numeric(columns);
        self.is_float = precompute_column_float(columns);
        Ok(())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        _columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        if self.empty_columns {
            return Ok(());
        }
        self.buf.clear();
        let col_count = self.escaped_cols_list.len();
        if !self.values_alias_supported {
            let is_first = !self.has_row;
            if is_first {
                self.buf.push_str("SELECT ");
                self.has_row = true;
            } else {
                self.buf.push_str("\nUNION ALL SELECT ");
            }
            for ci in 0..col_count {
                if ci > 0 {
                    self.buf.push_str(", ");
                }
                write_sql_literal_in_column(
                    &mut self.buf,
                    self.db,
                    self.is_numeric.get(ci).copied().unwrap_or(false),
                    self.is_float.get(ci).copied().unwrap_or(false),
                    row.get(ci).unwrap_or(&CellValue::Null),
                    &mut self.itoa_buf,
                    &mut self.ryu_buf,
                );
                if is_first {
                    self.buf.push_str(" AS ");
                    self.buf.push_str(&self.escaped_cols_list[ci]);
                }
            }
            return out.write_all(self.buf.as_bytes());
        }
        if !self.has_row {
            self.buf.push_str("SELECT ");
            self.buf.push_str(&self.escaped_cols);
            self.buf.push_str("\nFROM (VALUES\n    (");
            self.has_row = true;
        } else {
            self.buf.push_str(",\n    (");
        }
        for ci in 0..col_count {
            if ci > 0 {
                self.buf.push_str(", ");
            }
            write_sql_literal_in_column(
                &mut self.buf,
                self.db,
                self.is_numeric.get(ci).copied().unwrap_or(false),
                self.is_float.get(ci).copied().unwrap_or(false),
                row.get(ci).unwrap_or(&CellValue::Null),
                &mut self.itoa_buf,
                &mut self.ryu_buf,
            );
        }
        self.buf.push(')');
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        if self.empty_columns {
            return Ok(());
        }
        if !self.has_row {
            return out.write_all(self.empty_rows_sql.as_bytes());
        }
        if !self.values_alias_supported {
            return out.write_all(b";");
        }
        self.buf.clear();
        self.buf.push_str(") AS ");
        self.buf.push_str(&self.alias_escaped);
        self.buf.push('(');
        self.buf.push_str(&self.escaped_cols);
        self.buf.push_str(");");
        out.write_all(self.buf.as_bytes())
    }
}

struct SqllyExportWriter {
    db: DatabaseType,
    col_count: usize,
    has_row: bool,
    buf: String,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl SqllyExportWriter {
    fn new(db: DatabaseType) -> Self {
        Self {
            db,
            col_count: 0,
            has_row: false,
            buf: String::with_capacity(512),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }
}

impl RowWriter for SqllyExportWriter {
    fn begin(&mut self, out: &mut dyn Write, columns: &[ResultColumn]) -> std::io::Result<()> {
        self.buf.clear();
        self.col_count = write_sqlly_export_header(&mut self.buf, self.db, columns);
        out.write_all(self.buf.as_bytes())
    }

    fn row(
        &mut self,
        out: &mut dyn Write,
        _columns: &[ResultColumn],
        row: &[CellValue],
    ) -> std::io::Result<()> {
        self.buf.clear();
        if self.has_row {
            self.buf.push_str(",\n");
        } else {
            self.has_row = true;
        }
        write_sqlly_export_row(
            &mut self.buf,
            self.col_count,
            row,
            &mut self.itoa_buf,
            &mut self.ryu_buf,
        );
        out.write_all(self.buf.as_bytes())
    }

    fn end(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        if self.has_row {
            out.write_all(b"\n  ]\n}\n")
        } else {
            out.write_all(b"  ]\n}\n")
        }
    }
}

/// Where the rows come from — captured on the UI thread, consumed on a worker.
pub enum ExportSource {
    /// Already-resident rows (non-spill sets, filtered/sorted order).
    Rows(Vec<Vec<CellValue>>),
    /// As `Rows`, with columns that `masking` masks while they are written.
    MaskedRows {
        rows: Vec<Vec<CellValue>>,
        masking: Box<ResultFormattingPreferences>,
    },
    /// Spill file: the worker opens its own `SpillReader` and streams `total`
    /// rows, masked by the formats in `masking`.
    Spill {
        path: String,
        total: usize,
        masking: Option<Box<ResultFormattingPreferences>>,
    },
}

impl ExportSource {
    fn masking(&self) -> Option<&ResultFormattingPreferences> {
        match self {
            Self::Rows(_) => None,
            Self::MaskedRows { masking, .. } => Some(masking),
            Self::Spill { masking, .. } => masking.as_deref(),
        }
    }

    pub fn masks(&self) -> ExportMasks {
        self.masking().map(ExportMasks::of).unwrap_or_default()
    }
}

/// `row` as it is written: masked, without the columns left out.
fn written_row(
    row: &[CellValue],
    columns: &[ResultColumn],
    masking: Option<&ResultFormattingPreferences>,
    export: &MaskedExport,
) -> Vec<CellValue> {
    let mut rows = vec![row.to_vec()];
    if let Some(prefs) = masking {
        rows = crate::result_cell_format::apply_export_masks(columns, rows, prefs);
    }
    export.row(&rows.pop().unwrap_or_default()).into_owned()
}

/// Write what comes before the rows, with the masked columns named.
fn begin_export(
    writer: &mut dyn RowWriter,
    out: &mut dyn Write,
    export: &MaskedExport,
) -> std::io::Result<()> {
    let mut head = Vec::new();
    writer.begin(&mut head, &export.columns)?;
    let head = String::from_utf8(head).map_err(std::io::Error::other)?;
    out.write_all(export.noted(head).as_bytes())
}

struct CountingWriter<W: Write> {
    inner: W,
    progress: TaskProgress,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.progress.add_bytes(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Buffered file sink with `CountingWriter` sitting directly around `File` so
/// progress tracks actual written (compressed) bytes and updates the atomic
/// counter once per 128 KiB flush instead of twice per row. Concrete so gzip
/// trailer, CRC32, and final flush errors are returned explicitly by
/// [`ExportSink::finish`] rather than dropped.
enum ExportSink {
    Plain(BufWriter<CountingWriter<std::fs::File>>),
    Gzip(BufWriter<flate2::write::GzEncoder<CountingWriter<std::fs::File>>>),
}

impl Write for ExportSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(w) => w.write(buf),
            Self::Gzip(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(w) => w.flush(),
            Self::Gzip(w) => w.flush(),
        }
    }
}

impl ExportSink {
    /// The file with everything in it, for [`StagedFile::commit_written`].
    fn finish(self) -> std::io::Result<std::fs::File> {
        let counted = match self {
            Self::Plain(w) => w.into_inner().map_err(|e| e.into_error())?,
            Self::Gzip(w) => w.into_inner().map_err(|e| e.into_error())?.finish()?,
        };
        Ok(counted.inner)
    }
}

/// I/O and writer failures carry library text, not catalog wording. Export
/// work runs off the UI thread, so every message here is a
/// [`DisplayMessage`] the UI resolves with `localization::message`.
fn raw_error(error: impl std::fmt::Display) -> DisplayMessage {
    DisplayMessage::raw(error.to_string())
}

fn open_export_sink(
    path: &Path,
    opts: &ExportOptions,
    progress: TaskProgress,
) -> Result<(StagedFile, ExportSink), DisplayMessage> {
    // Scheduled exports and table exports name a file inside a folder that
    // may not exist yet.
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            crate::localization::deferred(
                "results.export_stream.create_directory_failed",
                &[
                    ("directory_path", &parent.display().to_string()),
                    ("error", &e.to_string()),
                ],
            )
        })?;
    }
    let staged = StagedFile::create(path).map_err(raw_error)?;
    let file = staged.open().map_err(raw_error)?;
    let counted = CountingWriter {
        inner: file,
        progress,
    };
    let sink = if opts.gzip {
        ExportSink::Gzip(BufWriter::with_capacity(
            EXPORT_BUF_CAPACITY,
            flate2::write::GzEncoder::new(counted, flate2::Compression::fast()),
        ))
    } else {
        ExportSink::Plain(BufWriter::with_capacity(EXPORT_BUF_CAPACITY, counted))
    };
    Ok((staged, sink))
}

/// Blocking; run on a background thread. Writes through a 128 KiB `BufWriter`,
/// checks `progress.is_cancelled()` in batches, bumps rows/bytes, and on
/// cancel/error leaves no partial file and an earlier one as it was. Returns
/// rows written.
/// Byte counts in the task chip are compressed size when `opts.gzip` is on.
pub fn run_export(
    path: &Path,
    format: ExportFormat,
    db: DatabaseType,
    columns: &[ResultColumn],
    source: ExportSource,
    progress: &TaskProgress,
    opts: &ExportOptions,
) -> Result<u64, DisplayMessage> {
    if progress.is_cancelled() {
        return Err(DisplayMessage::raw(CANCELLED));
    }

    let masks = source.masks();
    let export = MaskedExport::new(format, columns, &masks)?;
    let final_path = gz_path(path, opts.gzip);
    let mut writer = writer_for(format, db, opts.clone()).expect("streamable format has a writer");

    let (staged, mut out) = open_export_sink(&final_path, opts, progress.clone())?;

    let mut rows_written = 0u64;

    let (rows, masking) = match source {
        ExportSource::Rows(rows) => (Ok(rows), None),
        ExportSource::MaskedRows { rows, masking } => (Ok(rows), Some(masking)),
        ExportSource::Spill {
            path,
            total,
            masking,
        } => (Err((path, total)), masking),
    };
    let masking = masking.as_deref();
    match rows {
        Ok(rows) => {
            begin_export(writer.as_mut(), &mut out, &export).map_err(raw_error)?;
            let mut batch = 0u64;
            for row in &rows {
                if batch >= PROGRESS_BATCH {
                    progress.add_rows(batch);
                    batch = 0;
                    if progress.is_cancelled() {
                        return Err(DisplayMessage::raw(CANCELLED));
                    }
                }
                let masked = masking.map(|_| written_row(row, columns, masking, &export));
                let row = masked.as_deref().unwrap_or(row);
                writer
                    .row(&mut out, &export.columns, row)
                    .map_err(raw_error)?;
                rows_written += 1;
                batch += 1;
            }
            if batch > 0 {
                progress.add_rows(batch);
                if progress.is_cancelled() {
                    return Err(DisplayMessage::raw(CANCELLED));
                }
            }
            writer.end(&mut out).map_err(raw_error)?;
        }
        Err((spill_path, total)) => {
            let Ok(mut reader) = SpillReader::open(&spill_path) else {
                return Err(crate::localization::deferred_text(
                    "results.export_stream.spill_open_failed",
                ));
            };
            begin_export(writer.as_mut(), &mut out, &export).map_err(raw_error)?;
            let mut offset = 0;
            while offset < total {
                if progress.is_cancelled() {
                    return Err(DisplayMessage::raw(CANCELLED));
                }
                let len = PAGE_ROWS.min(total - offset);
                let mut write_err: Option<std::io::Error> = None;
                let mut chunk_rows = 0u64;
                reader
                    .visit_range(offset, len, |row| {
                        if write_err.is_some() {
                            return;
                        }
                        let masked = masking.map(|_| written_row(row, columns, masking, &export));
                        let row = masked.as_deref().unwrap_or(row);
                        if let Err(e) = writer.row(&mut out, &export.columns, row) {
                            write_err = Some(e);
                            return;
                        }
                        chunk_rows += 1;
                    })
                    .map_err(raw_error)?;
                if let Some(e) = write_err {
                    return Err(raw_error(e));
                }
                rows_written += chunk_rows;
                if chunk_rows > 0 {
                    progress.add_rows(chunk_rows);
                }
                offset += len;
            }
            writer.end(&mut out).map_err(raw_error)?;
        }
    }

    let file = out.finish().map_err(raw_error)?;
    staged
        .commit_written(file)
        .map_err(|error| error.message())?;
    Ok(rows_written)
}

/// Offloads blocking file/compression work from multi-threaded Tokio worker
/// tasks without panicking on single-threaded runtimes, `block_on` threads, or
/// non-Tokio executors that merely hold a `Handle::enter` guard.
#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn run_blocking<R>(f: impl FnOnce() -> R) -> R {
    if tokio::task::try_id().is_some()
        && matches!(
            tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()),
            Ok(tokio::runtime::RuntimeFlavor::MultiThread)
        )
    {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// Streams each table's `SELECT *` through the row writer into its target
/// file. Errors are collected per table; cancel stops after the current table.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub async fn run_table_exports(
    services: sqlly_services::Services,
    mut profile: sqlly_core::ConnectionProfile,
    database: String,
    db: DatabaseType,
    targets: Vec<TableExportTarget>,
    format: ExportFormat,
    opts: ExportOptions,
    progress: TaskProgress,
    mut on_table: impl FnMut(usize, &str) + Send,
) -> Vec<(TableExportTarget, Result<u64, DisplayMessage>)> {
    profile.database = Some(database);
    let mut results = Vec::new();
    for (index, target) in targets.into_iter().enumerate() {
        if progress.is_cancelled() {
            results.push((target, Err(DisplayMessage::raw(CANCELLED))));
            break;
        }
        on_table(index, &target.table);
        let outcome =
            export_query_to_file(&services, &profile, &target, format, db, &opts, &progress).await;
        let stop = outcome.as_ref().err().is_some_and(|e| *e == CANCELLED);
        results.push((target, outcome));
        if stop {
            break;
        }
    }
    results
}

#[cfg(not(target_arch = "wasm32"))]
async fn export_query_to_file(
    services: &sqlly_services::Services,
    profile: &sqlly_core::ConnectionProfile,
    target: &TableExportTarget,
    format: ExportFormat,
    db: DatabaseType,
    opts: &ExportOptions,
    progress: &TaskProgress,
) -> Result<u64, DisplayMessage> {
    let path = &target.path;
    let mut writer = writer_for(format, db, opts.clone()).ok_or_else(|| {
        crate::localization::deferred(
            "results.export_stream.not_streamable_format",
            &[("format_name", format.label())],
        )
    })?;
    let (staged, mut out) = run_blocking(|| open_export_sink(path, opts, progress.clone()))?;
    // Full values: an export writes every cell whole, never the 8 KiB
    // preview the grid paints. Rows past the spill threshold still stream
    // through the spill file, so memory stays bounded.
    let handle = match services
        .queries
        .execute_full_values(profile, None, &target.sql, 256)
        .await
    {
        Ok(handle) => handle,
        Err(err) => {
            return Err(err.message());
        }
    };
    let mut events = handle.events;
    match stream_query_events(&mut events, writer.as_mut(), &mut out, progress).await {
        Ok(rows) => {
            let file = run_blocking(|| out.finish()).map_err(raw_error)?;
            run_blocking(|| staged.commit_written(file)).map_err(|error| error.message())?;
            Ok(rows)
        }
        Err(stop) => {
            let _ = services.queries.cancel(&handle.task_id).await;
            Err(match stop {
                StreamStop::Cancelled => DisplayMessage::raw(CANCELLED),
                StreamStop::Failed(message) => message,
            })
        }
    }
}

/// Why [`stream_query_events`] stopped early.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq, Eq)]
enum StreamStop {
    /// The task chip's cancel was pressed.
    Cancelled,
    Failed(DisplayMessage),
}

/// Write one query's single result set through `writer`, row by row.
///
/// Rows past the executor's spill threshold (or byte budget) are not
/// forwarded as `Rows`; they arrive only in the spill file named by the
/// final `SpillManifest`, so the tail is paged from that file — without it
/// an export silently stopped at the threshold. A second result set is
/// refused rather than appended under the first set's header, and a query
/// that ends without `Completed` is an error, not a short file.
#[cfg(not(target_arch = "wasm32"))]
async fn stream_query_events(
    events: &mut tokio::sync::mpsc::Receiver<QueryEvent>,
    writer: &mut (dyn RowWriter + Send),
    out: &mut (dyn Write + Send),
    progress: &TaskProgress,
) -> Result<u64, StreamStop> {
    let io = |e: std::io::Error| StreamStop::Failed(raw_error(e));
    let mut columns: Vec<ResultColumn> = Vec::new();
    // The result set being exported (the first one that has columns).
    let mut export_index: Option<usize> = None;
    // Rows of that set received as `Rows` events (forwarded prefix).
    let mut forwarded = 0usize;
    let mut rows_written = 0u64;
    let mut completed = false;
    let multiple = || {
        StreamStop::Failed(crate::localization::deferred_text(
            "results.export_stream.multiple_result_sets",
        ))
    };
    while let Some(event) = events.recv().await {
        if progress.is_cancelled() {
            return Err(StreamStop::Cancelled);
        }
        match event {
            QueryEvent::ResultSet {
                index,
                columns: cols,
            } => {
                if cols.is_empty() {
                    continue;
                }
                match export_index {
                    None => {
                        export_index = Some(index);
                        columns = cols;
                        run_blocking(|| writer.begin(out, &columns)).map_err(io)?;
                    }
                    Some(current) if current == index => {}
                    Some(_) => return Err(multiple()),
                }
            }
            QueryEvent::Rows { index, rows } => {
                match export_index {
                    None => {
                        return Err(StreamStop::Failed(crate::localization::deferred_text(
                            "results.export_stream.rows_before_metadata",
                        )));
                    }
                    Some(current) if current != index => return Err(multiple()),
                    Some(_) => {}
                }
                let batch_count = run_blocking(|| -> Result<u64, StreamStop> {
                    let mut count = 0u64;
                    for row in &rows {
                        if count.is_multiple_of(PROGRESS_BATCH) && progress.is_cancelled() {
                            return Err(StreamStop::Cancelled);
                        }
                        writer.row(out, &columns, row).map_err(io)?;
                        count += 1;
                    }
                    Ok(count)
                })?;
                forwarded += batch_count as usize;
                rows_written += batch_count;
                if batch_count > 0 {
                    progress.add_rows(batch_count);
                }
            }
            QueryEvent::SpillManifest { manifest } => {
                let outcome = run_blocking(|| {
                    let mut outcome = Ok(());
                    for spilled in &manifest.result_sets {
                        if outcome.is_ok() && Some(spilled.result_set_index) == export_index {
                            outcome = write_spilled_tail(
                                spilled,
                                forwarded,
                                writer,
                                out,
                                &columns,
                                progress,
                                &mut rows_written,
                            );
                        }
                        // This consumer owns the files once the manifest arrives.
                        remove_spill_files(&spilled.spill_file);
                    }
                    outcome
                });
                outcome?;
            }
            QueryEvent::Error { message } => {
                return Err(StreamStop::Failed(DisplayMessage::raw(message)));
            }
            QueryEvent::Cancelled => {
                return Err(StreamStop::Failed(crate::localization::deferred_text(
                    "results.export_stream.cancelled_before_finish",
                )));
            }
            QueryEvent::Completed { .. } => {
                completed = true;
                break;
            }
            _ => {}
        }
    }
    if !completed {
        return Err(StreamStop::Failed(crate::localization::deferred_text(
            "results.export_stream.stopped_before_completion",
        )));
    }
    if export_index.is_some() {
        run_blocking(|| writer.end(out)).map_err(io)?;
    }
    Ok(rows_written)
}

/// Page rows `forwarded..row_count` of a spilled set from its file.
#[cfg(not(target_arch = "wasm32"))]
fn write_spilled_tail(
    spilled: &sqlly_services::query::SpillResultSetData,
    forwarded: usize,
    writer: &mut (dyn RowWriter + Send),
    out: &mut (dyn Write + Send),
    columns: &[ResultColumn],
    progress: &TaskProgress,
    rows_written: &mut u64,
) -> Result<(), StreamStop> {
    if spilled.row_count <= forwarded {
        return Ok(());
    }
    let mut reader = SpillReader::open(&spilled.spill_file).map_err(|_| {
        StreamStop::Failed(crate::localization::deferred_text(
            "results.export_stream.tail_spill_open_failed",
        ))
    })?;
    let mut offset = forwarded;
    while offset < spilled.row_count {
        if progress.is_cancelled() {
            return Err(StreamStop::Cancelled);
        }
        let len = PAGE_ROWS.min(spilled.row_count - offset);
        let mut write_err: Option<std::io::Error> = None;
        let visited = reader
            .visit_range(offset, len, |row| {
                if write_err.is_some() {
                    return;
                }
                if let Err(e) = writer.row(out, columns, row) {
                    write_err = Some(e);
                }
            })
            .map_err(|e| StreamStop::Failed(raw_error(e)))?;
        if let Some(e) = write_err {
            return Err(StreamStop::Failed(raw_error(e)));
        }
        if visited != len {
            return Err(StreamStop::Failed(crate::localization::deferred(
                "results.export_stream.spill_ended_early",
                &[
                    ("offset", &offset.to_string()),
                    ("total_rows", &spilled.row_count.to_string()),
                ],
            )));
        }
        let added = visited as u64;
        *rows_written += added;
        progress.add_rows(added);
        offset += len;
    }
    Ok(())
}

/// Delete a spill file and its `.idx` sidecar (readers must be dropped
/// first on Windows).
#[cfg(not(target_arch = "wasm32"))]
fn remove_spill_files(spill_file: &str) {
    let _ = std::fs::remove_file(format!("{spill_file}.idx"));
    let _ = std::fs::remove_file(spill_file);
}

/// Streams the first result set of `sql` to `path` as CSV or JSON Lines —
/// the scheduled query-export path. Runs untracked (no task chip): the
/// scheduler surfaces progress through the schedule's last-result line.
#[cfg(not(target_arch = "wasm32"))]
pub async fn export_sql_to_file(
    services: &sqlly_services::Services,
    profile: &sqlly_core::ConnectionProfile,
    sql: &str,
    path: &Path,
    format: ExportFormat,
    db: DatabaseType,
    opts: &ExportOptions,
) -> Result<u64, DisplayMessage> {
    let target = TableExportTarget {
        schema: String::new(),
        table: String::new(),
        sql: sql.to_string(),
        path: path.to_path_buf(),
    };
    export_query_to_file(
        services,
        profile,
        &target,
        format,
        db,
        opts,
        &TaskProgress::default(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::ResultColumn;

    fn sample_columns() -> Vec<ResultColumn> {
        vec![
            ResultColumn {
                name: "id".into(),
                data_type: "int".into(),
                nullable: false,
            },
            ResultColumn {
                name: "name".into(),
                data_type: "nvarchar".into(),
                nullable: true,
            },
            ResultColumn {
                name: "active".into(),
                data_type: "bit".into(),
                nullable: false,
            },
        ]
    }

    fn sample_rows(n: usize) -> Vec<Vec<CellValue>> {
        (0..n)
            .map(|i| {
                vec![
                    CellValue::I64(i as i64),
                    CellValue::String(format!("row{i}")),
                    CellValue::Bool(i % 2 == 0),
                ]
            })
            .collect()
    }

    /// Unique per call: parallel tests sharing a tag can read the same clock
    /// value (macOS resolves to microseconds), so a counter disambiguates.
    fn temp_export_path(tag: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "sqlly_export_{}_{}_{}_{}.out",
            tag,
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        path
    }

    fn default_csv_opts() -> ExportOptions {
        ExportOptions::default_for(ExportFormat::Csv)
    }

    #[test]
    fn stream_csv_matches_whole_document_renderer() {
        let cols = sample_columns();
        let rows = sample_rows(10);
        let path = temp_export_path("csv");
        let progress = TaskProgress::default();
        let opts = default_csv_opts();
        run_export(
            &path,
            ExportFormat::Csv,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Rows(rows.clone()),
            &progress,
            &opts,
        )
        .unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        let want = crate::result_export::csv(&cols, &rows, true);
        assert_eq!(got, want);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn stream_tsv_matches() {
        let cols = sample_columns();
        let rows = sample_rows(10);
        let path = temp_export_path("tsv");
        let progress = TaskProgress::default();
        let opts = ExportOptions::default_for(ExportFormat::Tsv);
        run_export(
            &path,
            ExportFormat::Tsv,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Rows(rows.clone()),
            &progress,
            &opts,
        )
        .unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        let want = crate::result_export::tsv(&cols, &rows, true);
        assert_eq!(got, want);
        std::fs::remove_file(&path).ok();
    }

    fn formula_rows() -> Vec<Vec<CellValue>> {
        vec![
            vec![
                CellValue::I64(-1),
                CellValue::String("=1+1".into()),
                CellValue::Bool(true),
            ],
            vec![
                CellValue::I64(2),
                CellValue::String("-12.5".into()),
                CellValue::Bool(false),
            ],
        ]
    }

    #[test]
    fn stream_csv_guards_spreadsheet_formulas() {
        let cols = sample_columns();
        let path = temp_export_path("csv_formula");
        let progress = TaskProgress::default();
        run_export(
            &path,
            ExportFormat::Csv,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Rows(formula_rows()),
            &progress,
            &default_csv_opts(),
        )
        .unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        assert_eq!(got, "id,name,active\n-1,\"'=1+1\",true\n2,-12.5,false");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn stream_tsv_guards_spreadsheet_formulas_unless_off() {
        let cols = sample_columns();
        for (formula_safe, want) in [
            (true, "id\tname\tactive\n-1\t'=1+1\ttrue\n2\t-12.5\tfalse"),
            (false, "id\tname\tactive\n-1\t=1+1\ttrue\n2\t-12.5\tfalse"),
        ] {
            let path = temp_export_path("tsv_formula");
            let progress = TaskProgress::default();
            let opts = ExportOptions {
                formula_safe,
                ..ExportOptions::default_for(ExportFormat::Tsv)
            };
            run_export(
                &path,
                ExportFormat::Tsv,
                DatabaseType::SqlServer,
                &cols,
                ExportSource::Rows(formula_rows()),
                &progress,
                &opts,
            )
            .unwrap();
            let got = std::fs::read_to_string(&path).unwrap();
            assert_eq!(got, want, "formula_safe = {formula_safe}");
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn stream_json_lines_matches() {
        let cols = sample_columns();
        let rows = sample_rows(10);
        let path = temp_export_path("jsonl");
        let progress = TaskProgress::default();
        let opts = ExportOptions::default_for(ExportFormat::JsonLines);
        run_export(
            &path,
            ExportFormat::JsonLines,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Rows(rows.clone()),
            &progress,
            &opts,
        )
        .unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        let want = crate::result_export::json_lines(&cols, &rows);
        assert_eq!(got, want);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn stream_json_lines_keeps_every_column_when_names_repeat() {
        let cols: Vec<ResultColumn> = (0..3)
            .map(|_| ResultColumn {
                name: "num".into(),
                data_type: "int".into(),
                nullable: false,
            })
            .collect();
        let rows = vec![vec![CellValue::I64(1), CellValue::I64(2), CellValue::I64(3)]; 2];
        let path = temp_export_path("jsonl");
        let progress = TaskProgress::default();
        let opts = ExportOptions::default_for(ExportFormat::JsonLines);
        run_export(
            &path,
            ExportFormat::JsonLines,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Rows(rows),
            &progress,
            &opts,
        )
        .unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            got,
            "{\"num\":1,\"num_2\":2,\"num_3\":3}\n{\"num\":1,\"num_2\":2,\"num_3\":3}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn stream_insert_matches_for_sql_server_and_postgres() {
        let cols = sample_columns();
        let rows = sample_rows(3);
        for db in [DatabaseType::SqlServer, DatabaseType::Postgres] {
            let path = temp_export_path("insert");
            let progress = TaskProgress::default();
            let opts = ExportOptions::default_for(ExportFormat::Insert);
            run_export(
                &path,
                ExportFormat::Insert,
                db,
                &cols,
                ExportSource::Rows(rows.clone()),
                &progress,
                &opts,
            )
            .unwrap();
            let got = std::fs::read_to_string(&path).unwrap();
            let want = crate::result_export::insert_statements_for(db, &cols, &rows, INSERT_TABLE);
            assert_eq!(got, want, "insert export for {db:?}");
            std::fs::remove_file(&path).ok();
        }
    }

    // https://github.com/TableProApp/TablePro/issues/2630
    #[test]
    fn stream_insert_for_mysql_uses_backticks_and_never_drops_tables() {
        let cols = sample_columns();
        let rows = sample_rows(2);
        for db in [DatabaseType::MySql, DatabaseType::MariaDb] {
            let path = temp_export_path("insert_mysql");
            let progress = TaskProgress::default();
            let opts = ExportOptions::default_for(ExportFormat::Insert);
            run_export(
                &path,
                ExportFormat::Insert,
                db,
                &cols,
                ExportSource::Rows(rows.clone()),
                &progress,
                &opts,
            )
            .unwrap();
            let got = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(&path).ok();
            assert!(
                got.contains("INSERT INTO `Results` (`id`, `name`, `active`)"),
                "{db:?}: {got}"
            );
            assert!(!got.contains('"'), "{db:?}: {got}");
            let upper = got.to_ascii_uppercase();
            assert!(!upper.contains("DROP TABLE"), "{db:?}: {got}");
            assert!(!upper.contains("CASCADE"), "{db:?}: {got}");
        }
    }

    #[test]
    fn spill_source_pages_every_row() {
        let mut spill_path = std::env::temp_dir();
        spill_path.push(format!(
            "sqlly_spill_export_{}_{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut w = sqlly_core::SpillWriter::create(&spill_path).unwrap();
        for i in 0..5000i64 {
            w.append(&[
                CellValue::I64(i),
                CellValue::String(format!("row{i}")),
                CellValue::Bool(i % 2 == 0),
            ])
            .unwrap();
        }
        w.finish().unwrap();

        let cols = sample_columns();
        let out_path = temp_export_path("spill_csv");
        let progress = TaskProgress::default();
        let opts = default_csv_opts();
        run_export(
            &out_path,
            ExportFormat::Csv,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Spill {
                path: spill_path.display().to_string(),
                total: 5000,
                masking: None,
            },
            &progress,
            &opts,
        )
        .unwrap();
        let text = std::fs::read_to_string(&out_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5001, "header + 5000 data rows");
        std::fs::remove_file(&out_path).ok();
        std::fs::remove_file(&spill_path).ok();
        std::fs::remove_file(format!("{}.idx", spill_path.display())).ok();
    }

    #[test]
    fn cancel_between_pages_removes_partial_file() {
        let cols = sample_columns();
        let rows = sample_rows(100);
        let path = temp_export_path("cancel");
        let progress = TaskProgress::default();
        progress.cancel();
        let opts = default_csv_opts();
        let err = run_export(
            &path,
            ExportFormat::Csv,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Rows(rows),
            &progress,
            &opts,
        )
        .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert!(!path.exists());
    }

    #[test]
    fn gzip_export_starts_with_magic_and_decompresses() {
        use std::io::Read;

        let cols = sample_columns();
        let rows = sample_rows(3);
        let path = temp_export_path("gzip");
        let progress = TaskProgress::default();
        let mut opts = default_csv_opts();
        opts.gzip = true;
        run_export(
            &path,
            ExportFormat::Csv,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Rows(rows.clone()),
            &progress,
            &opts,
        )
        .unwrap();
        let gz_path = gz_path(&path, true);
        let bytes = std::fs::read(&gz_path).unwrap();
        assert_eq!(bytes[0], 0x1f);
        assert_eq!(bytes[1], 0x8b);
        let mut dec = flate2::read::GzDecoder::new(bytes.as_slice());
        let mut plain = String::new();
        dec.read_to_string(&mut plain).unwrap();
        let want = crate::result_export::csv(&cols, &rows, true);
        assert_eq!(plain, want);
        assert_eq!(
            progress.bytes(),
            bytes.len() as u64,
            "CountingWriter must count exact compressed bytes written"
        );
        std::fs::remove_file(&gz_path).ok();
    }

    #[test]
    fn empty_insert_export_writes_empty_file_matching_whole_document_renderer() {
        let cols = sample_columns();
        let path = temp_export_path("empty_insert");
        let progress = TaskProgress::default();
        let opts = ExportOptions::default_for(ExportFormat::Insert);
        let written = run_export(
            &path,
            ExportFormat::Insert,
            DatabaseType::SqlServer,
            &cols,
            ExportSource::Rows(Vec::new()),
            &progress,
            &opts,
        )
        .expect("empty insert succeeds");
        assert_eq!(written, 0);
        let content = std::fs::read_to_string(&path).expect("empty insert file exists");
        assert_eq!(content, "");
        std::fs::remove_file(&path).ok();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn csv_writer() -> Box<dyn RowWriter + Send> {
        writer_for(
            ExportFormat::Csv,
            DatabaseType::Postgres,
            ExportOptions::default_for(ExportFormat::Csv),
        )
        .expect("csv writer")
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn stream(events: Vec<QueryEvent>) -> (Result<u64, StreamStop>, String) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(events.len().max(1));
        for event in events {
            tx.send(event).await.expect("send");
        }
        drop(tx);
        let mut writer = csv_writer();
        let mut out = Vec::new();
        let result =
            stream_query_events(&mut rx, writer.as_mut(), &mut out, &TaskProgress::default()).await;
        (result, String::from_utf8(out).expect("utf8"))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn spilled_tail_is_exported_and_its_files_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = dir.path().join("set0.spill");
        let rows = sample_rows(5);
        let mut spill_writer = sqlly_core::SpillWriter::create(&spill).expect("spill");
        for row in &rows {
            spill_writer.append(row).expect("append");
        }
        drop(spill_writer.finish().expect("finish"));
        let manifest = sqlly_services::query::SpillManifestData {
            result_sets: vec![sqlly_services::query::SpillResultSetData {
                result_set_index: 0,
                columns: sample_columns(),
                row_count: 5,
                spill_file: spill.display().to_string(),
            }],
            messages: Vec::new(),
            error: None,
            elapsed_ms: None,
        };
        // Only the first two rows were forwarded before suppression.
        let (result, text) = stream(vec![
            QueryEvent::ResultSet {
                index: 0,
                columns: sample_columns(),
            },
            QueryEvent::Rows {
                index: 0,
                rows: rows[..2].to_vec(),
            },
            QueryEvent::SpillManifest { manifest },
            QueryEvent::Completed { elapsed_ms: 1 },
        ])
        .await;
        assert_eq!(result, Ok(5), "all five rows, not just the forwarded two");
        let want = crate::result_export::csv(&sample_columns(), &rows, true);
        assert_eq!(text.replace("\r\n", "\n"), want.replace("\r\n", "\n"));
        assert!(!spill.exists(), "spill file removed");
        assert!(!dir.path().join("set0.spill.idx").exists(), "index removed");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn second_result_set_is_refused_not_appended() {
        let (result, _) = stream(vec![
            QueryEvent::ResultSet {
                index: 0,
                columns: sample_columns(),
            },
            QueryEvent::Rows {
                index: 0,
                rows: sample_rows(1),
            },
            QueryEvent::ResultSet {
                index: 1,
                columns: sample_columns()[..1].to_vec(),
            },
            QueryEvent::Completed { elapsed_ms: 1 },
        ])
        .await;
        match result {
            Err(StreamStop::Failed(message)) => {
                assert!(message.contains("more than one result set"), "{message}")
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn server_cancel_or_missing_completion_is_an_error() {
        let header = QueryEvent::ResultSet {
            index: 0,
            columns: sample_columns(),
        };
        let (result, _) = stream(vec![header.clone(), QueryEvent::Cancelled]).await;
        assert!(matches!(result, Err(StreamStop::Failed(_))));
        let (result, _) = stream(vec![header]).await;
        assert!(matches!(result, Err(StreamStop::Failed(_))));
    }

    /// Table and scheduled query exports run the query in full-values mode:
    /// a 20 KiB cell is written whole, not as the grid's 8 KiB preview.
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn query_export_writes_a_20_kib_cell_whole() {
        let mut profile = sqlly_core::ConnectionProfile::sql_login(
            "sqlite-export-test",
            ":memory:",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = sqlly_core::DatabaseType::Sqlite;
        let services = sqlly_services::Services::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.csv");
        let rows = export_sql_to_file(
            &services,
            &profile,
            "SELECT 1 AS id, replace(hex(zeroblob(10240)), '00', 'ab') AS body",
            &path,
            ExportFormat::Csv,
            DatabaseType::Sqlite,
            &default_csv_opts(),
        )
        .await
        .expect("export");
        assert_eq!(rows, 1);
        let text = std::fs::read_to_string(&path).expect("export file");
        let whole = "ab".repeat(10 * 1024);
        assert!(
            text.contains(&whole),
            "the 20 KiB cell must be exported whole ({} bytes written)",
            text.len()
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn export_sink_creates_the_missing_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nightly").join("out.csv");
        let (staged, sink) =
            open_export_sink(&path, &default_csv_opts(), TaskProgress::default()).expect("open");
        let file = sink.finish().expect("finish");
        staged.commit_written(file).expect("commit");
        assert!(path.exists());
    }

    /// The file a person exports to again keeps what it had until the new
    /// export is whole, with and without compression.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_earlier_export_survives_a_failed_and_a_cancelled_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cols = sample_columns();
        for gzip in [false, true] {
            let path = dir.path().join("out.csv");
            let mut opts = default_csv_opts();
            opts.gzip = gzip;
            let export = |source: ExportSource, progress: &TaskProgress| {
                let format = ExportFormat::Csv;
                run_export(
                    &path,
                    format,
                    DatabaseType::Sqlite,
                    &cols,
                    source,
                    progress,
                    &opts,
                )
            };
            let progress = TaskProgress::default();
            export(ExportSource::Rows(sample_rows(3)), &progress).expect("export");
            let file = gz_path(&path, gzip);
            let earlier = std::fs::read(&file).expect("read");
            let files = || std::fs::read_dir(dir.path()).expect("list").count();
            let count = files();

            // The rows on disk end before all of them were read.
            let spill = dir.path().join("rows.spill");
            let mut out = sqlly_core::SpillWriter::create(&spill).expect("spill");
            for row in sample_rows(10) {
                out.append(&row).expect("append");
            }
            drop(out.finish().expect("finish"));
            let bytes = std::fs::read(&spill).expect("read");
            std::fs::write(&spill, &bytes[..bytes.len() / 2]).expect("cut");
            let cut = ExportSource::Spill {
                path: spill.display().to_string(),
                total: 10,
                masking: None,
            };
            assert!(export(cut, &progress).is_err());
            remove_spill_files(&spill.display().to_string());
            assert_eq!(std::fs::read(&file).expect("read"), earlier);

            // Cancelled once rows are on their way.
            let cancelled = TaskProgress::default();
            let watched = cancelled.clone();
            let person = std::thread::spawn(move || {
                while watched.rows() == 0 {
                    std::thread::yield_now();
                }
                watched.cancel();
            });
            let error = export(ExportSource::Rows(sample_rows(300_000)), &cancelled).unwrap_err();
            person.join().expect("person");
            assert_eq!(error, CANCELLED);
            assert_eq!(std::fs::read(&file).expect("read"), earlier);
            assert_eq!(files(), count, "nothing is left over");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_earlier_table_export_survives_a_failed_query() {
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        };
        let mut profile = sqlly_core::ConnectionProfile::sql_login("t", ":memory:", "", secret);
        profile.database_type = sqlly_core::DatabaseType::Sqlite;
        let services = sqlly_services::Services::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.csv");
        for (sql, works) in [
            ("SELECT 4711 AS id", true),
            ("SELECT * FROM missing", false),
            // Fails after rows have arrived.
            (
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000) SELECT CASE WHEN i = 4999 THEN abs(-9223372036854775808) ELSE i END AS id FROM n",
                false,
            ),
        ] {
            let done = export_sql_to_file(
                &services,
                &profile,
                sql,
                &path,
                ExportFormat::Csv,
                DatabaseType::Sqlite,
                &default_csv_opts(),
            )
            .await;
            assert_eq!(done.is_ok(), works, "{sql}: {done:?}");
            let text = std::fs::read_to_string(&path).expect("read");
            assert!(text.contains("4711"), "{sql}: {text}");
            assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 1);
        }
    }

    #[test]
    fn gz_path_appends_extension() {
        assert_eq!(gz_path(Path::new("a.csv"), true), PathBuf::from("a.csv.gz"));
        assert_eq!(
            gz_path(Path::new("a.csv.gz"), true),
            PathBuf::from("a.csv.gz")
        );
    }

    #[test]
    fn all_streamable_formats_match_whole_document_renderers() {
        let cols = vec![
            ResultColumn {
                name: "id".into(),
                data_type: "int".into(),
                nullable: false,
            },
            ResultColumn {
                name: "amount".into(),
                data_type: "decimal(10,2)".into(),
                nullable: true,
            },
            ResultColumn {
                name: "note".into(),
                data_type: "nvarchar".into(),
                nullable: true,
            },
            ResultColumn {
                name: "raw".into(),
                data_type: "varbinary".into(),
                nullable: true,
            },
        ];
        let populated = vec![
            vec![
                CellValue::I64(1),
                CellValue::String("12.50".into()),
                CellValue::String("a, \"b\" | <c>&d\ne".into()),
                CellValue::Bytes(vec![0xDE, 0xAD]),
            ],
            vec![
                CellValue::I64(2),
                CellValue::Null,
                CellValue::String("=SUM(A1)".into()),
                CellValue::Null,
            ],
        ];
        let formats = [
            ExportFormat::Csv,
            ExportFormat::Tsv,
            ExportFormat::Json,
            ExportFormat::JsonLines,
            ExportFormat::Markdown,
            ExportFormat::Html,
            ExportFormat::Xml,
            ExportFormat::Insert,
            ExportFormat::TempTable,
            ExportFormat::SqlValues,
            ExportFormat::SqllyExport,
        ];
        for format in formats {
            assert!(is_streamable(format), "{format:?} should be streamable");
            for db in [
                DatabaseType::SqlServer,
                DatabaseType::Postgres,
                DatabaseType::MySql,
                DatabaseType::Sqlite,
            ] {
                for rows in [Vec::new(), populated.clone()] {
                    let opts = ExportOptions::default_for(format);
                    let path = temp_export_path("parity");
                    let progress = TaskProgress::default();
                    run_export(
                        &path,
                        format,
                        db,
                        &cols,
                        ExportSource::Rows(rows.clone()),
                        &progress,
                        &opts,
                    )
                    .unwrap();
                    let got = std::fs::read_to_string(&path)
                        .unwrap()
                        .replace("\r\n", "\n");
                    std::fs::remove_file(&path).ok();
                    let want = crate::results::export_text_for_format_with(
                        format, db, &cols, &rows, &opts,
                    )
                    .unwrap()
                    .replace("\r\n", "\n");
                    assert_eq!(
                        got,
                        want,
                        "mismatch for {format:?} / {db:?} / {} rows",
                        rows.len()
                    );
                }
            }
        }
    }

    #[test]
    fn stream_csv_and_tsv_without_header_have_no_leading_newline() {
        let cols = sample_columns();
        let rows = sample_rows(2);
        for format in [ExportFormat::Csv, ExportFormat::Tsv] {
            let mut opts = ExportOptions::default_for(format);
            opts.header_row = false;
            let path = temp_export_path("nohdr");
            let progress = TaskProgress::default();
            run_export(
                &path,
                format,
                DatabaseType::SqlServer,
                &cols,
                ExportSource::Rows(rows.clone()),
                &progress,
                &opts,
            )
            .unwrap();
            let got = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(&path).ok();
            let want = crate::results::export_text_for_format_with(
                format,
                DatabaseType::SqlServer,
                &cols,
                &rows,
                &opts,
            )
            .unwrap();
            assert_eq!(got, want, "{format:?} without header");
        }
    }
}

#[cfg(test)]
#[path = "export_perf_bench.rs"]
mod export_perf_bench;
