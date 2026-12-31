//! One result set of a management command, read by column name so a service
//! version that adds, drops or reorders columns never shifts a value.

use chrono::{DateTime, Utc};
use sqlly_core::{CellValue, ResultColumn};

/// The first result set of one command, as the query service delivered it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RawTable {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    /// Rows past the reader's cap arrived and were dropped.
    pub truncated: bool,
}

impl RawTable {
    /// The first of `names` the table has, matched without case. Pass the
    /// older and newer spellings of a column that was renamed.
    pub fn column(&self, names: &[&str]) -> Option<usize> {
        names.iter().find_map(|wanted| {
            self.columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(wanted))
        })
    }

    pub fn cell(&self, row: usize, names: &[&str]) -> Option<&CellValue> {
        self.rows.get(row)?.get(self.column(names)?)
    }

    /// Trimmed text, `None` when absent, null or blank. Numbers and booleans
    /// read as their text.
    pub fn text(&self, row: usize, names: &[&str]) -> Option<String> {
        let text = match self.cell(row, names)? {
            CellValue::String(s) => s.trim().to_string(),
            CellValue::I64(n) => n.to_string(),
            CellValue::F64(f) => f.to_string(),
            CellValue::Bool(b) => b.to_string(),
            CellValue::Null | CellValue::Bytes(_) => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    /// A finite number, also when the service sent it as text.
    pub fn number(&self, row: usize, names: &[&str]) -> Option<f64> {
        match self.cell(row, names)? {
            CellValue::I64(n) => Some(*n as f64),
            CellValue::F64(f) => Some(*f),
            CellValue::String(s) => s.trim().parse().ok(),
            _ => None,
        }
        .filter(|n: &f64| n.is_finite())
    }

    /// A whole number, without a trip through floating point when the
    /// service sent an integer.
    pub fn integer(&self, row: usize, names: &[&str]) -> Option<i64> {
        match self.cell(row, names)? {
            CellValue::I64(n) => Some(*n),
            CellValue::String(s) => s.trim().parse().ok(),
            CellValue::F64(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9e15 => {
                Some(*f as i64)
            }
            _ => None,
        }
    }

    /// Kusto sends booleans as `true`, `1` or `"1"` depending on the command.
    pub fn boolean(&self, row: usize, names: &[&str]) -> Option<bool> {
        match self.cell(row, names)? {
            CellValue::Bool(b) => Some(*b),
            CellValue::I64(n) => Some(*n != 0),
            CellValue::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    /// A UTC time from ISO 8601 text.
    /// The service writes "never" as the first moment of year 1.
    pub fn time(&self, row: usize, names: &[&str]) -> Option<DateTime<Utc>> {
        let text = self.text(row, names)?;
        if text.starts_with("0001-01-01") {
            return None;
        }
        DateTime::parse_from_rfc3339(&text)
            .map(|t| t.with_timezone(&Utc))
            .ok()
            .or_else(|| {
                chrono::NaiveDateTime::parse_from_str(&text, "%Y-%m-%dT%H:%M:%S%.f")
                    .or_else(|_| {
                        chrono::NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S%.f")
                    })
                    .ok()
                    .map(|t| t.and_utc())
            })
    }

    /// A `dynamic` value, which arrives as JSON text.
    pub fn json(&self, row: usize, names: &[&str]) -> Option<serde_json::Value> {
        serde_json::from_str(&self.text(row, names)?).ok()
    }

    /// A table of text cells, for tests and samples.
    pub fn from_text(columns: &[&str], rows: &[&[&str]]) -> Self {
        Self {
            columns: columns
                .iter()
                .map(|name| ResultColumn {
                    name: (*name).to_string(),
                    data_type: "string".to_string(),
                    nullable: true,
                })
                .collect(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| CellValue::String((*cell).to_string()))
                        .collect()
                })
                .collect(),
            truncated: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_by_name_whatever_the_order_case_or_wire_type() {
        let mut table = RawTable::from_text(
            &["ishealthy", "Rows", "At"],
            &[&["1", "42", "2026-12-24T10:00:00.1234567Z"]],
        );
        table.rows[0][1] = CellValue::I64(i64::MAX);
        assert_eq!(table.boolean(0, &["IsHealthy"]), Some(true));
        assert_eq!(table.integer(0, &["RowCount", "Rows"]), Some(i64::MAX));
        assert_eq!(
            table.time(0, &["At"]).map(|t| t.timestamp()),
            Some(1_798_106_400)
        );
        assert_eq!(table.text(0, &["Missing"]), None);
        assert_eq!(table.text(9, &["Rows"]), None);
    }
}
