//! Writing a job's rows to a file. The file appears whole or not at all, and
//! never replaces another one.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use arrow_array::{
    ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray,
};
use sqlly_core::CellValue;
use sqlly_lance::{DataType, ExportOptions, Field, Schema, TransferFormat};
use tokio_util::sync::CancellationToken;

use super::ExportFormat;
use crate::analytics::value::format_float;
use crate::report::doc::{TableBlock, TableColumn};
use crate::report::format::ColumnKind;
use crate::tool_read::ToolTable;

/// Rows of the largest export. A longer result is refused, not cut.
pub const MAX_ROWS: usize = 1_000_000;

pub fn check_free(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Err(format!(
            "{} already exists; put {{date}} or {{time}} in the output's name",
            path.display()
        )),
        Err(_) => Ok(()),
    }
}

/// `table` is already masked.
pub async fn write(
    format: ExportFormat,
    table: ToolTable,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<(), String> {
    check_free(path)?;
    let folder = super::file::folder(path);
    std::fs::create_dir_all(folder)
        .map_err(|e| format!("cannot make {}: {e}", folder.display()))?;
    if format == ExportFormat::Parquet {
        return parquet(&table, folder, path, cancel).await;
    }
    let target = path.to_path_buf();
    let folder = folder.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let bytes = match format {
            ExportFormat::Excel => {
                crate::report::xlsx::excel_xlsx(&table.columns, &table.rows, "Result", "Result")
            }
            ExportFormat::Csv | ExportFormat::Parquet => {
                let columns = table
                    .columns
                    .iter()
                    .map(|c| TableColumn::new(&c.name, &c.data_type))
                    .collect();
                // Guarded: a spreadsheet must not run a cell as a formula.
                crate::report::csv::table_csv(&TableBlock::new(columns, table.rows), true)
                    .into_bytes()
            }
        };
        let failed = |e: std::io::Error| format!("cannot write {}: {e}", target.display());
        let mut file = tempfile::NamedTempFile::new_in(&folder).map_err(failed)?;
        file.write_all(&bytes).map_err(failed)?;
        file.as_file().sync_all().map_err(failed)?;
        file.persist_noclobber(&target)
            .map_err(|e| failed(e.error))?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn parquet(
    table: &ToolTable,
    folder: &Path,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let batch = record_batch(table)?;
    let schema = batch.schema();
    let name = path.file_name().ok_or("the output has no file name")?;
    let report = sqlly_lance::export_batches(
        folder,
        Path::new(name),
        TransferFormat::Parquet,
        schema,
        futures::stream::iter([Ok(batch)]),
        ExportOptions {
            max_rows: MAX_ROWS as u64,
            max_bytes: sqlly_lance::MAX_TRANSFER_FILE_BYTES,
            ..ExportOptions::default()
        },
        cancel,
        |_| {},
    )
    .await
    .map_err(|e| e.to_string())?;
    if report.is_complete() {
        Ok(())
    } else {
        Err("the file was not written: it was cancelled or grew past 1 GB".into())
    }
}

fn record_batch(table: &ToolTable) -> Result<RecordBatch, String> {
    let mut fields = Vec::new();
    let mut arrays: Vec<ArrayRef> = Vec::new();
    for (index, column) in table.columns.iter().enumerate() {
        let cells: Vec<&CellValue> = table
            .rows
            .iter()
            .map(|row| row.get(index).unwrap_or(&CellValue::Null))
            .collect();
        let (kind, array) = typed(ColumnKind::infer(&column.data_type), &cells)
            .unwrap_or_else(|| (DataType::Utf8, text(&cells)));
        fields.push(Field::new(&column.name, kind, true));
        arrays.push(array);
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).map_err(|e| e.to_string())
}

/// The column in its declared type, or `None` when a value does not fit it
/// exactly (also a masked one): then the whole column is text.
fn typed(kind: ColumnKind, cells: &[&CellValue]) -> Option<(DataType, ArrayRef)> {
    fn all<T>(
        cells: &[&CellValue],
        read: impl Fn(&CellValue) -> Option<T>,
    ) -> Option<Vec<Option<T>>> {
        cells
            .iter()
            .map(|cell| match cell {
                CellValue::Null => Some(None),
                cell => read(cell).map(Some),
            })
            .collect()
    }
    Some(match kind {
        ColumnKind::Integer => {
            let values = all(cells, |cell| match cell {
                CellValue::I64(n) => Some(*n),
                CellValue::String(text) => text.trim().parse().ok(),
                _ => None,
            })?;
            (DataType::Int64, Arc::new(Int64Array::from(values)))
        }
        ColumnKind::Float => {
            let values = all(cells, |cell| match cell {
                CellValue::F64(n) => Some(*n),
                _ => None,
            })?;
            (DataType::Float64, Arc::new(Float64Array::from(values)))
        }
        ColumnKind::Bool => {
            let values = all(cells, |cell| match cell {
                CellValue::Bool(b) => Some(*b),
                _ => None,
            })?;
            (DataType::Boolean, Arc::new(BooleanArray::from(values)))
        }
        ColumnKind::Binary => {
            let values: Vec<Option<&[u8]>> = cells
                .iter()
                .map(|cell| match cell {
                    CellValue::Null => Some(None),
                    CellValue::Bytes(bytes) => Some(Some(bytes.as_slice())),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            (DataType::Binary, Arc::new(BinaryArray::from(values)))
        }
        // Decimals and times stay as the server wrote them, digit for digit.
        _ => return None,
    })
}

fn text(cells: &[&CellValue]) -> ArrayRef {
    let values: Vec<Option<String>> = cells
        .iter()
        .map(|cell| match cell {
            CellValue::Null => None,
            CellValue::Bool(b) => Some(b.to_string()),
            CellValue::I64(n) => Some(n.to_string()),
            CellValue::F64(n) => Some(format_float(*n)),
            CellValue::String(text) => Some(text.clone()),
            CellValue::Bytes(bytes) => Some(format!("0x{}", super::condition::hex(bytes))),
        })
        .collect();
    Arc::new(StringArray::from(values))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::ResultColumn;

    fn table() -> ToolTable {
        let column = |name: &str, data_type: &str| ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        };
        ToolTable {
            columns: vec![column("id", "bigint"), column("pin", "int")],
            rows: vec![
                vec![CellValue::I64(1), CellValue::String("[masked]".into())],
                vec![CellValue::Null, CellValue::Null],
            ],
            truncated: false,
        }
    }

    #[test]
    fn a_value_that_does_not_fit_makes_its_column_text() {
        let batch = record_batch(&table()).unwrap();
        assert_eq!(batch.schema().field(0).data_type(), &DataType::Int64);
        assert_eq!(batch.schema().field(1).data_type(), &DataType::Utf8);
        assert_eq!(batch.num_rows(), 2);
    }

    #[tokio::test]
    async fn every_format_is_written_once_and_never_over_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        for (format, name, magic) in [
            (ExportFormat::Csv, "a.csv", &b"id"[..]),
            (ExportFormat::Excel, "a.xlsx", b"PK"),
            (ExportFormat::Parquet, "a.parquet", b"PAR1"),
        ] {
            let path = dir.path().join("out").join(name);
            write(format, table(), &path, &cancel).await.unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let start = bytes.strip_prefix(b"\"").unwrap_or(&bytes);
            assert!(start.starts_with(magic), "{name}");
            assert!(write(format, table(), &path, &cancel).await.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }
}
