//! A result set as text cells, so one reader serves the app's grid rows, a
//! JSON export and an MCP answer.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

/// One row, read by column name. A missing column, a null and a value that
/// does not parse all read as `None`: callers never see an invented zero.
#[derive(Clone, Copy)]
pub struct Row<'a> {
    columns: &'a [String],
    cells: &'a [Option<String>],
}

impl Rows {
    pub fn new(columns: &[&str], rows: Vec<Vec<Option<String>>>) -> Self {
        Self {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows,
        }
    }

    /// Reads either an array of objects, or an object with `columns` (names,
    /// or objects with a `name`) and `rows` (arrays), as SQLly's own query
    /// tools answer.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
        Self::from_value(&value)
    }

    pub fn from_value(value: &Value) -> Result<Self, String> {
        if let Value::Array(items) = value {
            let mut columns: Vec<String> = Vec::new();
            for item in items {
                let object = item
                    .as_object()
                    .ok_or("expected an array of objects, one per row")?;
                for name in object.keys() {
                    if !columns.contains(name) {
                        columns.push(name.clone());
                    }
                }
            }
            let rows = items
                .iter()
                .map(|item| columns.iter().map(|c| cell_text(item.get(c))).collect())
                .collect();
            return Ok(Self { columns, rows });
        }
        let (Some(columns), Some(rows)) = (
            value.get("columns").and_then(Value::as_array),
            value.get("rows").and_then(Value::as_array),
        ) else {
            return Err("expected an array of rows, or an object with columns and rows".into());
        };
        let columns: Vec<String> = columns
            .iter()
            .map(|c| {
                c.as_str()
                    .or_else(|| c.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .ok_or("a column has no name")
            })
            .collect::<Result<_, _>>()?;
        let rows = rows
            .iter()
            .map(|row| match row {
                Value::Array(cells) => Ok((0..columns.len())
                    .map(|i| cell_text(cells.get(i)))
                    .collect()),
                Value::Object(_) => Ok(columns.iter().map(|c| cell_text(row.get(c))).collect()),
                _ => Err("a row is neither an array nor an object".to_string()),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { columns, rows })
    }

    pub fn iter(&self) -> impl Iterator<Item = Row<'_>> {
        self.rows.iter().map(|cells| Row {
            columns: &self.columns,
            cells,
        })
    }

    pub fn has(&self, column: &str) -> bool {
        self.columns.iter().any(|c| c.eq_ignore_ascii_case(column))
    }
}

fn cell_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

impl<'a> Row<'a> {
    pub fn text(&self, column: &str) -> Option<&'a str> {
        let at = self
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(column))?;
        self.cells.get(at)?.as_deref()
    }

    pub fn string(&self, column: &str) -> Option<String> {
        self.text(column)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn number(&self, column: &str) -> Option<f64> {
        self.text(column)?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    }

    pub fn whole(&self, column: &str) -> Option<i64> {
        let text = self.text(column)?.trim();
        text.parse::<i64>()
            .ok()
            .or_else(|| self.number(column).map(|n| n as i64))
    }

    /// `bit` and `int` flags: 0 and 1, or `true` and `false`.
    pub fn flag(&self, column: &str) -> Option<bool> {
        match self.text(column)?.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        }
    }

    pub fn time(&self, column: &str) -> Option<DateTime<Utc>> {
        parse_time(self.text(column)?)
    }
}

/// A timestamp from Fabric, which reports UTC.
pub fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t.with_timezone(&Utc));
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
        .map(|t| t.and_utc())
}

/// Why a read failed, as far as the server's message says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadProblem {
    Forbidden,
    /// The capacity is over its limit and refused the query.
    Throttled,
    /// A column this item's version does not have.
    MissingColumn,
    /// The view or table is not there.
    MissingObject,
    Other,
}

pub fn classify_error(message: &str) -> ReadProblem {
    let m = message.to_lowercase();
    if m.contains("invalid column name") {
        ReadProblem::MissingColumn
    } else if m.contains("invalid object name") || m.contains("failed to resolve table") {
        ReadProblem::MissingObject
    } else if m.contains("capacity constraint")
        || m.contains("throttl")
        || m.contains("capacity limit")
        || m.contains("capacitylimitexceeded")
    {
        ReadProblem::Throttled
    } else if m.contains("permission") || m.contains("denied") || m.contains("not authorized") {
        ReadProblem::Forbidden
    } else {
        ReadProblem::Other
    }
}

/// The middle value; the mean of the two middle ones for an even count.
pub(crate) fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_json_shapes_read_the_same() {
        let objects = Rows::from_json(r#"[{"a":1,"b":"x"},{"a":null,"b":"y"}]"#).unwrap();
        let grid = Rows::from_json(r#"{"columns":["a",{"name":"b"}],"rows":[[1,"x"],[null,"y"]]}"#)
            .unwrap();
        assert_eq!(objects, grid);
        assert!(Rows::from_json("3").is_err());
        assert!(Rows::from_json("[1]").is_err());
    }

    #[test]
    fn a_short_row_a_null_and_junk_are_missing_not_zero() {
        let rows =
            Rows::from_json(r#"{"columns":["n","m"],"rows":[[null],["masked","7.0"]]}"#).unwrap();
        let read: Vec<_> = rows.iter().map(|r| (r.number("n"), r.whole("M"))).collect();
        assert_eq!(read, [(None, None), (None, Some(7))]);
        assert_eq!(rows.iter().next().unwrap().number("absent"), None);
    }

    #[test]
    fn times_read_with_and_without_a_zone() {
        let want = parse_time("2026-12-20T10:00:00Z").unwrap();
        for text in [
            "2026-12-20T10:00:00.000",
            "2026-12-20 10:00:00",
            "2026-12-20T12:00:00+02:00",
        ] {
            assert_eq!(parse_time(text), Some(want), "{text}");
        }
        assert_eq!(parse_time("yesterday"), None);
    }

    #[test]
    fn errors_are_told_apart() {
        for (message, want) in [
            (
                "Invalid column name 'is_accelerated'.",
                ReadProblem::MissingColumn,
            ),
            (
                "Invalid object name 'queryinsights.x'.",
                ReadProblem::MissingObject,
            ),
            (
                "The query was rejected due to current capacity constraints.",
                ReadProblem::Throttled,
            ),
            (
                "The user does not have permission to perform this action.",
                ReadProblem::Forbidden,
            ),
            ("Connection reset", ReadProblem::Other),
        ] {
            assert_eq!(classify_error(message), want, "{message}");
        }
    }

    #[test]
    fn median_of_odd_even_and_none() {
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&mut [4.0, 1.0, 2.0, 3.0]), Some(2.5));
        assert_eq!(median(&mut []), None);
    }
}
