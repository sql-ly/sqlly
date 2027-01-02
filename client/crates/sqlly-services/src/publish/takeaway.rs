//! The sentence beside a result. Every rule states something that is true of
//! the rows shown, whatever the column means: which value is highest, or how
//! the first and last compare. None adds rows up or guesses at a cause.

use std::collections::HashSet;

use sqlly_core::CellValue;

use super::labels::PublishLabels;
use crate::report::ReportLabels;
use crate::report::doc::TableBlock;
use crate::report::format::{ColumnKind, Temporal, cell_number, cell_temporal, format_cell};

fn day(value: &CellValue) -> Option<chrono::NaiveDateTime> {
    match cell_temporal(value)? {
        Temporal::Date(d) => d.and_hms_opt(0, 0, 0),
        Temporal::DateTime(t) => Some(t),
        Temporal::Time(_) => None,
    }
}

/// A number that names something instead of measuring it.
fn is_key(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let last = name
        .rsplit(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or(&name);
    matches!(
        last,
        "id" | "key" | "no" | "nr" | "number" | "code" | "zip" | "year" | "month" | "day"
    )
}

/// The takeaway for `table`. `measure` and `by` are the columns a chart draws;
/// without them the only measure and the only label column are used.
pub fn compute(
    table: &TableBlock,
    measure: Option<&str>,
    by: Option<&str>,
    labels: &PublishLabels,
) -> String {
    let rows = &table.rows;
    let count = rows.len().to_string();
    if rows.is_empty() {
        return labels.rule_empty.clone();
    }
    let text = rule(table, measure, by, labels)
        .unwrap_or_else(|| ReportLabels::fill(&labels.rule_rows, &[("count", &count)]));
    if table.completeness.is_complete() {
        text
    } else {
        ReportLabels::fill(&labels.rule_part, &[("count", &count), ("text", &text)])
    }
}

fn rule(
    table: &TableBlock,
    measure: Option<&str>,
    by: Option<&str>,
    labels: &PublishLabels,
) -> Option<String> {
    let kinds: Vec<ColumnKind> = table.columns.iter().map(|c| c.kind()).collect();
    let only = |test: &dyn Fn(usize) -> bool| {
        let mut found = (0..kinds.len()).filter(|i| test(*i));
        let first = found.next()?;
        found.next().is_none().then_some(first)
    };
    let value = match measure {
        Some(name) => table.column_index(name)?,
        None => only(&|i| kinds[i].is_numeric() && !is_key(&table.columns[i].name))?,
    };
    let show = |row: &[CellValue], i: usize| {
        row.get(i).map_or_else(String::new, |v| {
            format_cell(v, kinds[i], &table.columns[i].format)
        })
    };
    let number = |row: &[CellValue]| row.get(value).and_then(|v| cell_number(v, kinds[value]));
    let name = table.columns[value].name.as_str();
    if let [row] = table.rows.as_slice() {
        number(row)?;
        return Some(ReportLabels::fill(
            &labels.rule_single,
            &[("measure", name), ("value", &show(row, value))],
        ));
    }
    let label = match by {
        Some(name) => table.column_index(name)?,
        None => only(&|i| i != value && !kinds[i].is_numeric())?,
    };
    // A label that comes twice has no one value to state.
    let mut seen = HashSet::new();
    let mut points = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        let text = show(row, label);
        if text.trim().is_empty() || !seen.insert(text) {
            return None;
        }
        if let Some(n) = number(row) {
            points.push((n, row.as_slice()));
        }
    }
    if points.len() < 2 {
        return None;
    }
    if kinds[label].is_temporal() {
        let mut dated = points
            .iter()
            .map(|(n, row)| Some((day(row.get(label)?)?, *n, *row)))
            .collect::<Option<Vec<_>>>()?;
        dated.sort_by_key(|(at, _, _)| *at);
        let (first, last) = (dated.first()?, dated.last()?);
        let template = match last.1.total_cmp(&first.1) {
            std::cmp::Ordering::Greater => &labels.rule_change_up,
            std::cmp::Ordering::Less => &labels.rule_change_down,
            std::cmp::Ordering::Equal => &labels.rule_change_flat,
        };
        return Some(ReportLabels::fill(
            template,
            &[
                ("measure", name),
                ("first_value", &show(first.2, value)),
                ("first", &show(first.2, label)),
                ("last_value", &show(last.2, value)),
                ("last", &show(last.2, label)),
            ],
        ));
    }
    let high = points.iter().max_by(|a, b| a.0.total_cmp(&b.0))?;
    let low = points.iter().min_by(|a, b| a.0.total_cmp(&b.0))?;
    // A tie for either end would name one of several.
    let ties = |n: f64| points.iter().filter(|(v, _)| *v == n).count();
    if ties(high.0) != 1 || ties(low.0) != 1 {
        return None;
    }
    Some(ReportLabels::fill(
        &labels.rule_high_low,
        &[
            ("measure", name),
            ("high_value", &show(high.1, value)),
            ("high", &show(high.1, label)),
            ("low_value", &show(low.1, value)),
            ("low", &show(low.1, label)),
        ],
    ))
}
