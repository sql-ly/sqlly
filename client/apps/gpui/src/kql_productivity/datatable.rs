//! `datatable` literals: rows of a result, delimited text, or a stored
//! table's columns written as a table the query carries with it.
//!
//! `datatable(Name:type, …)[value, …]` takes literals only, so a cell whose
//! value has no literal of its column's type turns that column into `string`
//! rather than losing or guessing the value.

use sqlly_core::{CellValue, ResultColumn};
use sqlly_intel::kql::{KqlColumn, KqlType};
use sqlly_kusto::text::unique_names;
use sqlly_lang::kql::json_path::quote_identifier;

use super::{cell_literal, cell_text};

/// The longest literal written, in bytes. A longer one is refused whole:
/// part of the rows would read as all of them.
pub const MAX_DATATABLE_BYTES: usize = 256 * 1024;

/// Why no literal was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatatableRefusal {
    TooLong,
    /// A column holds bytes, which have no KQL literal.
    Bytes,
    NoColumns,
}

/// The type a `datatable` column of this Kusto type is declared with.
fn declared(ty: KqlType) -> &'static str {
    if ty == KqlType::Unknown {
        KqlType::String.name()
    } else {
        ty.name()
    }
}

/// `value` as a literal a `datatable` of `ty` accepts; `None` when there is
/// none (the column is then written as `string`).
fn literal(ty: KqlType, value: &CellValue) -> Option<String> {
    if matches!(value, CellValue::Null) {
        // Kusto strings are never null.
        return Some(match ty {
            KqlType::String | KqlType::Unknown => "''".to_string(),
            _ => format!("{}(null)", declared(ty)),
        });
    }
    let text = cell_literal(declared(ty), value)?;
    Some(match ty {
        KqlType::String | KqlType::Unknown | KqlType::Bool => text,
        // `-1` alone is an expression, and a bare number is a `long`.
        KqlType::Long if text.starts_with('-') => format!("long({text})"),
        KqlType::Long => text,
        KqlType::Int => format!("int({text})"),
        KqlType::Real if text.starts_with('-') => format!("real({text})"),
        KqlType::Real => text,
        KqlType::Dynamic => {
            let raw = cell_text(value)?;
            if serde_json::from_str::<serde::de::IgnoredAny>(&raw).is_ok() {
                format!("dynamic({})", raw.trim())
            } else {
                format!("dynamic({text})")
            }
        }
        // `cell_literal` falls back to `todatetime('…')` and friends, which
        // are calls, not literals.
        KqlType::Decimal | KqlType::DateTime | KqlType::TimeSpan | KqlType::Guid => {
            if !text.starts_with(&format!("{}(", ty.name())) {
                return None;
            }
            text
        }
    })
}

/// The rows as one `datatable` literal, a row per line.
pub fn datatable_literal(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
) -> Result<String, DatatableRefusal> {
    if columns.is_empty() {
        return Err(DatatableRefusal::NoColumns);
    }
    let mut types: Vec<KqlType> = columns
        .iter()
        .map(|c| KqlType::parse(&c.data_type))
        .collect();
    let mut cells: Vec<Vec<String>> = Vec::with_capacity(columns.len());
    let mut bytes = 0;
    for (index, ty) in types.iter_mut().enumerate() {
        let value = |row: &Vec<CellValue>| row.get(index).cloned().unwrap_or(CellValue::Null);
        let written = |ty: KqlType| -> Option<Vec<String>> {
            let mut size = 0;
            let mut out = Vec::new();
            for row in rows {
                let text = literal(ty, &value(row))?;
                size += text.len();
                out.push(text);
                // Long enough to be refused below: stop reading.
                if size > MAX_DATATABLE_BYTES {
                    break;
                }
            }
            Some(out)
        };
        let column = match written(*ty) {
            Some(column) => column,
            None => {
                *ty = KqlType::String;
                match written(KqlType::String) {
                    Some(column) => column,
                    None if rows
                        .iter()
                        .any(|row| matches!(row.get(index), Some(CellValue::Bytes(_)))) =>
                    {
                        return Err(DatatableRefusal::Bytes);
                    }
                    None => return Err(DatatableRefusal::TooLong),
                }
            }
        };
        bytes += column.iter().map(String::len).sum::<usize>();
        if bytes > MAX_DATATABLE_BYTES {
            return Err(DatatableRefusal::TooLong);
        }
        cells.push(column);
    }
    let names = unique_names(columns.iter().map(|c| c.name.as_str()));
    let mut out = header(names.iter().map(String::as_str).zip(types));
    if rows.is_empty() {
        out.push_str("[]");
        return Ok(out);
    }
    out.push_str("\n[\n");
    for row in 0..rows.len() {
        out.push_str("    ");
        for (index, column) in cells.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            out.push_str(&column[row]);
        }
        out.push_str(if row + 1 < rows.len() { ",\n" } else { "\n" });
    }
    out.push(']');
    if out.len() > MAX_DATATABLE_BYTES {
        return Err(DatatableRefusal::TooLong);
    }
    Ok(out)
}

fn header<'a>(columns: impl Iterator<Item = (&'a str, KqlType)>) -> String {
    let columns: Vec<String> = columns
        .map(|(name, ty)| format!("{}:{}", quote_identifier(name), declared(ty)))
        .collect();
    format!("datatable({})", columns.join(", "))
}

/// An empty table with a stored table's columns, to fill in by hand.
/// `None` when no column is known.
pub fn empty_datatable(columns: &[KqlColumn]) -> Option<String> {
    (!columns.is_empty())
        .then(|| header(columns.iter().map(|c| (c.name.as_str(), c.ty))) + "\n[\n]")
}

/// Text copied from a spreadsheet or a CSV file (a header line, then rows,
/// split by tabs or commas) as a `datatable`. `None` when it is not such a
/// table, so a selected query never offers the conversion.
pub fn delimited_to_datatable(text: &str) -> Option<Result<String, DatatableRefusal>> {
    let text = text.trim_matches(['\r', '\n']);
    let first = text.lines().next()?;
    let separator = if first.contains('\t') { '\t' } else { ',' };
    let mut records = split_records(text, separator)?;
    let width = records.first()?.len();
    if width < 2 || records.len() < 2 || records.iter().any(|r| r.len() != width) {
        return None;
    }
    let names = records.remove(0);
    // A header names columns; code split at commas does not look like that.
    if names.iter().any(|name| {
        name.trim().is_empty() || name.contains(['(', ')', '|', '=', '\'', '"', ';', '[', ']'])
    }) {
        return None;
    }
    let columns: Vec<ResultColumn> = names
        .iter()
        .enumerate()
        .map(|(index, name)| ResultColumn {
            name: name.trim().to_string(),
            data_type: inferred(records.iter().map(|r| r[index].trim()))
                .name()
                .to_string(),
            nullable: true,
        })
        .collect();
    let rows: Vec<Vec<CellValue>> = records
        .into_iter()
        .map(|record| {
            record
                .into_iter()
                .zip(&columns)
                .map(|(cell, column)| {
                    if cell.trim().is_empty() && column.data_type != KqlType::String.name() {
                        CellValue::Null
                    } else {
                        CellValue::String(cell)
                    }
                })
                .collect()
        })
        .collect();
    Some(datatable_literal(&columns, &rows))
}

/// Records of delimited text, with `"…"` quoting (`""` is one quote).
/// `None` when a quote is never closed.
fn split_records(text: &str, separator: char) -> Option<Vec<Vec<String>>> {
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    cell.push('"');
                }
                '"' => quoted = false,
                _ => cell.push(c),
            }
        } else if c == '"' && cell.is_empty() {
            quoted = true;
        } else if c == separator {
            record.push(std::mem::take(&mut cell));
        } else if c == '\n' {
            record.push(std::mem::take(&mut cell));
            records.push(std::mem::take(&mut record));
        } else if !(c == '\r' && chars.peek() == Some(&'\n')) {
            cell.push(c);
        }
    }
    if quoted {
        return None;
    }
    record.push(cell);
    records.push(record);
    Some(records)
}

/// The type every non-empty value reads as, else `string`. A number that
/// would not print back the same (`007`, `1e5`) is text.
fn inferred<'a>(values: impl Iterator<Item = &'a str> + Clone) -> KqlType {
    let filled = values.filter(|v| !v.is_empty());
    if filled.clone().next().is_none() {
        return KqlType::String;
    }
    let all = |test: fn(&str) -> bool| filled.clone().all(test);
    let long = |v: &str| v.parse::<i64>().is_ok_and(|n| n.to_string() == v);
    let real = |v: &str| {
        let digits = v.strip_prefix('-').unwrap_or(v);
        v.parse::<f64>().is_ok()
            && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
            && (digits == "0" || digits.starts_with("0.") || !digits.starts_with(['0', '.']))
            // More digits than a real keeps.
            && digits.len() <= 16
    };
    let date = |v: &str| {
        let b = v.as_bytes();
        b.len() >= 10
            && b[..10].iter().enumerate().all(|(i, c)| {
                if i == 4 || i == 7 {
                    *c == b'-'
                } else {
                    c.is_ascii_digit()
                }
            })
            && (b.len() == 10 || matches!(b[10], b'T' | b' '))
            && b[10..]
                .iter()
                .all(|c| c.is_ascii_digit() || matches!(c, b'T' | b' ' | b':' | b'.' | b'Z'))
    };
    if all(long) {
        KqlType::Long
    } else if all(real) {
        KqlType::Real
    } else if all(|v| matches!(v, "true" | "false")) {
        KqlType::Bool
    } else if all(date) {
        KqlType::DateTime
    } else {
        KqlType::String
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, ty: &str) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            data_type: ty.into(),
            nullable: true,
        }
    }

    fn s(text: &str) -> CellValue {
        CellValue::String(text.into())
    }

    #[test]
    fn every_type_is_written_as_a_literal_of_its_column() {
        let columns = [
            column("Id", "long"),
            column("we ird'x", "string"),
            column("At", "datetime"),
            column("Took", "timespan"),
            column("Bag", "dynamic"),
            column("N", "int"),
        ];
        let rows = vec![
            vec![
                CellValue::I64(-5),
                s("it's | take 1"),
                s("2026-01-02T03:04:05Z"),
                s("1.02:03:04"),
                s("{\"a\": [1]}"),
                CellValue::I64(3),
            ],
            vec![CellValue::Null; 6],
        ];
        assert_eq!(
            datatable_literal(&columns, &rows).unwrap(),
            "datatable(Id:long, ['we ird\\'x']:string, At:datetime, Took:timespan, Bag:dynamic, N:int)\n[\n    \
             long(-5), 'it\\'s | take 1', datetime(2026-01-02T03:04:05Z), timespan(1.02:03:04), dynamic({\"a\": [1]}), int(3),\n    \
             long(null), '', datetime(null), timespan(null), dynamic(null), int(null)\n]"
        );
    }

    /// A masked number column shows text; the column follows it.
    #[test]
    fn a_value_without_a_literal_makes_the_column_text() {
        let rows = vec![vec![CellValue::I64(1)], vec![s("***")]];
        assert_eq!(
            datatable_literal(&[column("Phone", "long")], &rows).unwrap(),
            "datatable(Phone:string)\n[\n    '1',\n    '***'\n]"
        );
        assert_eq!(
            datatable_literal(&[column("B", "string")], &[vec![CellValue::Bytes(vec![1])]]),
            Err(DatatableRefusal::Bytes)
        );
    }

    #[test]
    fn too_many_rows_are_refused_not_cut() {
        let rows = vec![vec![s(&"x".repeat(1000))]; 400];
        assert_eq!(
            datatable_literal(&[column("T", "string")], &rows),
            Err(DatatableRefusal::TooLong)
        );
    }

    #[test]
    fn repeated_and_empty_names_become_usable() {
        assert_eq!(
            datatable_literal(
                &[
                    column("a", "long"),
                    column("a", "long"),
                    column("", "long"),
                    column("a_2", "long"),
                ],
                &[]
            )
            .unwrap(),
            "datatable(a:long, a_3:long, Column3:long, a_2:long)[]"
        );
    }

    #[test]
    fn pasted_text_reads_as_a_table_and_code_does_not() {
        assert_eq!(
            delimited_to_datatable("Zip\tCount\tNote\r\n00501\t3\t\"a, b\"\r\n10001\t\tx")
                .unwrap()
                .unwrap(),
            "datatable(Zip:string, ['Count']:long, Note:string)\n[\n    \
             '00501', 3, 'a, b',\n    '10001', long(null), 'x'\n]"
        );
        for code in [
            "StormEvents\n| take 5",
            "T | project a, b\n| extend c = 1, d = 2",
            "a, b\n1, 2, 3",
            "one line, only",
        ] {
            assert_eq!(delimited_to_datatable(code), None, "{code}");
        }
    }

    #[test]
    fn a_stored_tables_columns_make_an_empty_table() {
        assert_eq!(
            empty_datatable(&[KqlColumn::new("A b", KqlType::Real)]).as_deref(),
            Some("datatable(['A b']:real)\n[\n]")
        );
        assert_eq!(empty_datatable(&[]), None);
    }
}
