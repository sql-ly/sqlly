//! The message a run sends: what happened, a snapshot of the rows and a
//! chart. Masked columns are hidden before anything is written.

use chrono::{DateTime, Utc};
use sqlly_core::CellValue;

use super::file::Chart;
use crate::analytics::value::cell_text;
use crate::delivery::{Attachment, Message};
use crate::masking::MASKED;
use crate::report::chart::{ChartSpec, Encoding};
use crate::report::doc::{Completeness, TableBlock, TableColumn};
use crate::report::labels::ReportLabels;
use crate::report::md::escape;
use crate::report::svg::{ChartOptions, render_chart, to_svg};
use crate::report::theme::LIGHT;
use crate::tool_read::ToolTable;

/// Replace every value of a hidden column.
pub fn mask(table: &mut ToolTable, hidden: &[bool]) {
    for row in &mut table.rows {
        for (index, cell) in row.iter_mut().enumerate() {
            // A column the masking code said nothing about is hidden too.
            if hidden.get(index).copied().unwrap_or(true) && !matches!(cell, CellValue::Null) {
                *cell = CellValue::String(MASKED.into());
            }
        }
    }
}

/// The first `limit` rows as a Markdown table. `table` is already masked.
pub fn snapshot(table: &ToolTable, limit: usize) -> String {
    const LONGEST: usize = 200;
    const COLUMNS: usize = 20;
    if table.columns.is_empty() {
        return String::new();
    }
    let columns = table.columns.len().min(COLUMNS);
    let line = |cells: Vec<String>| format!("| {} |\n", cells.join(" | "));
    let mut out = line(
        table.columns[..columns]
            .iter()
            .map(|c| escape(&c.name))
            .collect(),
    );
    out.push_str(&line(vec!["---".into(); columns]));
    for row in table.rows.iter().take(limit) {
        out.push_str(&line(
            (0..columns)
                .map(|index| {
                    let text = row.get(index).and_then(cell_text).unwrap_or_default();
                    let mut short: String = text.chars().take(LONGEST).collect();
                    if short.len() < text.len() {
                        short.push('…');
                    }
                    escape(&short)
                })
                .collect(),
        ));
    }
    let shown = table.rows.len().min(limit);
    let total = table.rows.len();
    if table.truncated {
        out.push_str(&format!(
            "\nShowing {shown} rows. The result was cut at {total} rows; there are more.\n"
        ));
    } else if shown < total {
        out.push_str(&format!("\nShowing {shown} of {total} rows.\n"));
    }
    if columns < table.columns.len() {
        out.push_str(&format!(
            "\nShowing {columns} of {} columns.\n",
            table.columns.len()
        ));
    }
    out
}

/// The chart as a PNG, or why there is none.
pub fn chart(
    chart: &Chart,
    table: &ToolTable,
    hidden: &[bool],
    title: &str,
) -> Result<Attachment, String> {
    for name in chart.x.iter().chain(&chart.y) {
        let index = table
            .column(&[name.as_str()])
            .ok_or_else(|| format!("the result has no column {name}"))?;
        if hidden.get(index).copied().unwrap_or(true) {
            return Err(format!("{name} is a masked column"));
        }
    }
    let spec = ChartSpec {
        kind: chart.kind,
        title: Some(title.to_string()),
        x: chart.x.as_deref().map(Encoding::new),
        y: chart.y.iter().map(Encoding::new).collect(),
        ..ChartSpec::default()
    };
    let mut block = TableBlock::new(
        table
            .columns
            .iter()
            .map(|c| TableColumn::new(&c.name, &c.data_type))
            .collect(),
        table.rows.clone(),
    );
    if table.truncated {
        block.completeness = Completeness::Truncated {
            cap: table.rows.len() as u64,
        };
    }
    let options = ChartOptions::new(&LIGHT, ReportLabels::english()).size(800.0, 450.0);
    let drawn = render_chart(&spec, &block, options);
    if drawn.error.is_some() {
        return Err("these columns do not make this kind of chart".into());
    }
    let bytes = crate::report::png::rasterize(&to_svg(&drawn.scene, "job"), 2.0)?;
    Ok(Attachment {
        file_name: "chart.png".into(),
        media_type: "image/png".into(),
        bytes,
    })
}

/// A sentence for a message that follows one whose fate is not known.
pub fn repeat_note(since: DateTime<Utc>) -> String {
    format!(
        "This may repeat a message from {}: the service did not say whether that one arrived.",
        since.format("%Y-%m-%d %H:%M UTC")
    )
}

pub fn message(
    job: &str,
    description: Option<&str>,
    headline: &str,
    details: &[String],
    table: Option<(&ToolTable, usize)>,
    attachments: Vec<Attachment>,
) -> Message {
    let mut parts: Vec<String> = Vec::new();
    if let Some(description) = description {
        parts.push(escape(description));
    }
    parts.extend(details.iter().map(|text| escape(text)));
    if let Some((table, limit)) = table.filter(|(_, limit)| *limit > 0) {
        parts.push(snapshot(table, limit));
    }
    Message {
        title: format!("{job}: {headline}"),
        markdown: parts.join("\n\n"),
        link: None,
        attachments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::ResultColumn;

    fn table(rows: usize) -> ToolTable {
        let column = |name: &str, data_type: &str| ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        };
        ToolTable {
            columns: vec![column("name", "text"), column("total", "bigint")],
            rows: (0..rows)
                .map(|i| {
                    vec![
                        CellValue::String(format!("a|b <@U1>\n{i}")),
                        CellValue::I64(i as i64),
                    ]
                })
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn a_value_cannot_break_the_table() {
        let text = snapshot(&table(2), 20);
        assert_eq!(text.lines().count(), 4, "{text}");
        assert!(text.contains("a\\|b"), "{text}");
    }

    #[test]
    fn missing_rows_are_said() {
        assert!(snapshot(&table(5), 2).contains("Showing 2 of 5 rows."));
        let mut cut = table(5);
        cut.truncated = true;
        assert!(snapshot(&cut, 2).contains("there are more"));
        assert!(!snapshot(&table(2), 2).contains("Showing"));
    }

    #[test]
    fn masked_and_untold_columns_are_hidden_everywhere() {
        let mut masked = table(2);
        mask(&mut masked, &[true]);
        let text = snapshot(&masked, 20);
        assert!(!text.contains("a\\|b"), "{text}");
        assert_eq!(masked.rows[1][1], CellValue::String(MASKED.into()));
        let wanted = Chart {
            kind: crate::report::ChartKind::Bar,
            x: Some("name".into()),
            y: vec!["total".into()],
        };
        assert!(chart(&wanted, &table(2), &[true, false], "x").is_err());
        assert!(chart(&wanted, &table(2), &[false, false], "x").is_ok());
    }
}
