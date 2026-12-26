//! The report as a page to sign, as plain text and as CSV.

use std::fmt::Write as _;

use super::report::{Example, Report, Shown, StructureStatus, TableReport, Totals, Verdict};
use super::words::grouped;

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            // Control and direction characters could disguise a value.
            c if c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn shown(value: &Shown) -> String {
    match &value.text {
        None => "NULL".to_string(),
        Some(text) if value.shortened => {
            format!("'{text}…' ({} long)", grouped(value.length))
        }
        Some(text) => format!("'{text}'"),
    }
}

fn count(n: Option<u64>) -> String {
    n.map_or_else(|| "–".to_string(), grouped)
}

fn sum_up(report: &Report) -> Vec<(&'static str, String)> {
    let side = |s: &super::report::SideReport| {
        let mut about = s.engine.clone();
        for (what, value) in [
            ("server", &s.server),
            ("database", &s.database),
            ("login", &s.login),
        ] {
            if !value.is_empty() {
                about = format!("{about}, {what} {value}");
            }
        }
        if s.indirect {
            about.push_str(", through a relay, proxy or tunnel");
        }
        if !s.schemas.is_empty() {
            about = format!("{about}, only schemas {}", s.schemas.join(", "));
        } else if !s.schemas_read.is_empty() {
            about = format!("{about}, schemas {}", s.schemas_read.join(", "));
        }
        format!("{} ({about})", s.connection)
    };
    let mut out = vec![
        ("Source", side(&report.source)),
        ("Target", side(&report.target)),
        ("Started", report.started_at.clone()),
        ("Finished", report.finished_at.clone()),
    ];
    if !report.earlier_runs.is_empty() {
        out.push(("Resumed from", report.earlier_runs.join(", ")));
    }
    out.push((
        "Plan",
        if report.plan_name.is_empty() {
            report.plan_fingerprint.clone()
        } else {
            format!("{} ({})", report.plan_name, report.plan_fingerprint)
        },
    ));
    out.push(("Made by", report.produced_by.clone()));
    out
}

/// Goes before every number counted in a table that was not read to the end.
fn at_least(table: &TableReport) -> &'static str {
    if table.cut_short() { "at least " } else { "" }
}

fn differences(table: &TableReport) -> String {
    let c = &table.counts;
    [
        (c.missing, "missing"),
        (c.extra, "extra"),
        (c.changed, "changed"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{}{} {what}", at_least(table), grouped(*n)))
    .collect::<Vec<_>>()
    .join(", ")
}

fn how_read(table: &TableReport) -> String {
    let by_checksum = table.ranges_by_checksum;
    match (by_checksum, table.ranges_done) {
        (_, 0) => String::new(),
        (0, _) => "every row read".to_string(),
        (n, all) if n == all => "server checksums".to_string(),
        (n, all) => format!(
            "server checksums for {} of {} parts, rows read for the rest",
            grouped(n),
            grouped(all)
        ),
    }
}

fn example_text(table: &TableReport, example: &Example) -> (String, Vec<String>) {
    let names: Vec<&str> = if table.key.is_empty() {
        table
            .columns
            .iter()
            .filter(|c| c.is_compared())
            .map(|c| c.source.as_str())
            .collect()
    } else {
        table.key.iter().map(String::as_str).collect()
    };
    let key = names
        .iter()
        .zip(&example.key)
        .map(|(name, value)| format!("{name} = {}", shown(value)))
        .collect::<Vec<_>>()
        .join(", ");
    let cells = example
        .cells
        .iter()
        .map(|cell| {
            let mut line = cell.column.clone();
            if let (Some(a), Some(b)) = (&cell.source, &cell.target) {
                let _ = write!(
                    line,
                    ": {} on the source, {} on the target",
                    shown(a),
                    shown(b)
                );
            }
            if let Some(hint) = cell.hint {
                let _ = write!(line, " ({})", hint.message());
            }
            line
        })
        .collect();
    (key, cells)
}

/// Plain text, for a terminal or a ticket.
pub fn text(report: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", report.outcome.message());
    for remark in report.remarks() {
        let _ = writeln!(out, "{remark}");
    }
    let _ = writeln!(out, "Tables: {}\n", report.summary());
    for (name, value) in sum_up(report) {
        let _ = writeln!(out, "{name}: {value}");
    }
    let tolerances = report.tolerances.messages();
    if tolerances.is_empty() {
        let _ = writeln!(out, "Tolerances: none");
    } else {
        let _ = writeln!(out, "Tolerances:");
        for line in tolerances {
            let _ = writeln!(out, "  {line}");
        }
    }
    for verdict in [
        Verdict::Different,
        Verdict::NotComparable,
        Verdict::NotChecked,
        Verdict::Matched,
    ] {
        let tables: Vec<&TableReport> = report
            .tables
            .iter()
            .filter(|t| t.verdict == verdict)
            .collect();
        if tables.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{} ({})", verdict.message(), tables.len());
        for table in tables {
            let _ = write!(out, "  {}", table.title());
            if table.source_rows.is_some() || table.target_rows.is_some() {
                let _ = write!(
                    out,
                    ": {} source rows, {} target rows",
                    count(table.source_rows),
                    count(table.target_rows)
                );
            }
            let found = differences(table);
            if !found.is_empty() {
                let _ = write!(out, "; {found}");
            }
            out.push('\n');
            for note in table.notes() {
                let _ = writeln!(out, "    {note}");
            }
            for column in table.columns.iter().filter(|c| c.incomparable.is_some()) {
                if let Some(why) = column.incomparable {
                    let _ = writeln!(
                        out,
                        "    {} ({} / {}): {}",
                        column.source,
                        column.source_type,
                        column.target_type,
                        why.message()
                    );
                }
            }
            if table.tolerances != report.tolerances {
                for line in table.tolerances.messages() {
                    let _ = writeln!(out, "    This table only: {line}");
                }
            }
            for example in table.examples.iter().take(5) {
                let (key, cells) = example_text(table, example);
                let _ = writeln!(out, "    {}: {key}", example.kind.message());
                for cell in cells {
                    let _ = writeln!(out, "      {cell}");
                }
            }
            if table.examples.len() > 5 {
                let _ = writeln!(
                    out,
                    "    {} more examples are in the full report",
                    table.examples.len() - 5
                );
            }
        }
    }
    let _ = writeln!(out, "\n{}", report.structure_status.message());
    for finding in &report.structure {
        let _ = writeln!(out, "  {}: {}", finding.table, finding.message());
    }
    out
}

fn csv_cell(text: &str) -> String {
    // A leading = + - @ would run as a formula in a spreadsheet.
    let text = if text.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{text}")
    } else {
        text.to_string()
    };
    if text.contains(['"', ',', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

/// One line per table.
pub fn csv(report: &Report) -> String {
    let mut out = String::from(
        "source,target,verdict,source_rows,target_rows,equal,missing,extra,changed,counts,key,compared_columns,parts,parts_done,parts_by_checksum,values_changed_by_tolerances,notes\r\n",
    );
    for table in &report.tables {
        let name = |t: &Option<super::plan::TableName>| {
            t.as_ref().map(ToString::to_string).unwrap_or_default()
        };
        let number = |n: Option<u64>| n.map(|n| n.to_string()).unwrap_or_default();
        let c = &table.counts;
        let tolerated: u64 = table.columns.iter().map(|c| c.tolerated).sum();
        let notes = table
            .notes()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        let cells = [
            name(&table.source),
            name(&table.target),
            table.verdict.message().into_fallback(),
            number(table.source_rows),
            number(table.target_rows),
            c.equal.to_string(),
            c.missing.to_string(),
            c.extra.to_string(),
            c.changed.to_string(),
            match (table.ranges_done, table.cut_short()) {
                (0, _) => String::new(),
                (_, true) => "at least".to_string(),
                _ => "complete".to_string(),
            },
            table.key.join(" "),
            table.compared_columns().to_string(),
            table.ranges.to_string(),
            table.ranges_done.to_string(),
            table.ranges_by_checksum.to_string(),
            tolerated.to_string(),
            notes,
        ];
        out.push_str(
            &cells
                .iter()
                .map(|c| csv_cell(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }
    out
}

const STYLE: &str = "
:root{color-scheme:light}
body{font:15px/1.5 system-ui,-apple-system,'Segoe UI',sans-serif;color:#1c1c1c;background:#fff;max-width:1100px;margin:2rem auto;padding:0 1.5rem}
h1{font-size:1.6rem;margin:0 0 .25rem}h2{font-size:1.2rem;margin:2rem 0 .5rem}h3{font-size:1rem;margin:1.5rem 0 .25rem;overflow-wrap:anywhere}
p{margin:.25rem 0}table{border-collapse:collapse;width:100%;margin:.5rem 0;font-size:.875rem}
th,td{text-align:left;padding:.35rem .6rem;border-bottom:1px solid #ddd;vertical-align:top;overflow-wrap:anywhere}
th{font-weight:600;border-bottom-color:#888}td.n,th.n{text-align:right;font-variant-numeric:tabular-nums;white-space:nowrap}
.v{font-weight:600;white-space:nowrap}.matched{color:#14632b}.different{color:#a31919}.other{color:#7a4b00}
dl{display:grid;grid-template-columns:max-content 1fr;gap:.2rem 1rem;margin:1rem 0}dt{font-weight:600}dd{margin:0;overflow-wrap:anywhere}
code{font:.85em ui-monospace,Menlo,Consolas,monospace}ul{margin:.25rem 0;padding-left:1.2rem}
.sign{display:grid;grid-template-columns:1fr 1fr;gap:2.5rem 3rem;margin-top:3rem;break-inside:avoid}.sign div{border-top:1px solid #1c1c1c;padding-top:.3rem}
@media print{body{margin:0;max-width:none}h3,tr{break-inside:avoid}h2,h3{break-after:avoid}}
";

fn class(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Matched => "matched",
        Verdict::Different => "different",
        _ => "other",
    }
}

/// A single page with no scripts and nothing loaded from elsewhere.
pub fn html(report: &Report) -> String {
    let mut out = String::new();
    let e = escape;
    let _ = write!(
        out,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\"><title>Migration check: {} to {}</title><style>{STYLE}</style></head><body><h1>{}</h1>{}<p>Tables: {}</p>",
        e(&report.source.connection),
        e(&report.target.connection),
        e(&report.outcome.message()),
        report
            .remarks()
            .iter()
            .map(|remark| format!("<p>{}</p>", e(remark)))
            .collect::<String>(),
        e(&report.summary())
    );
    out.push_str("<dl>");
    for (name, value) in sum_up(report) {
        let _ = write!(out, "<dt>{name}</dt><dd>{}</dd>", e(&value));
    }
    out.push_str("</dl><h2>Tolerances</h2>");
    let tolerances = report.tolerances.messages();
    if tolerances.is_empty() {
        out.push_str("<p>None. Values had to be exactly equal.</p>");
    } else {
        out.push_str("<ul>");
        for line in &tolerances {
            let _ = write!(out, "<li>{}</li>", e(line));
        }
        out.push_str("</ul>");
    }
    out.push_str("<h2>What the results mean</h2><ul><li><b>Matched</b>: every row and every column on both sides was compared and is equal.</li><li><b>Different</b>: at least one row or value differs. All differences are counted; some are shown. Where a number says <i>at least</i>, the table was not read to the end and more rows may differ.</li><li><b>Not comparable</b>: a column pair has no agreed common form.</li><li><b>Not checked</b>: something was left out, stopped, could not be read, or changed during the check.</li></ul><p>The check covers what the accounts of these two connections can see. Tables or rows hidden from them by permissions or row-level security are not in this report.</p>");
    out.push_str("<h2>Tables</h2><table><thead><tr><th>Table</th><th>Result</th><th class=n>Source rows</th><th class=n>Target rows</th><th>Differences</th><th>Notes</th></tr></thead><tbody>");
    for table in &report.tables {
        let notes: Vec<String> = table.notes().iter().map(|n| e(n)).collect();
        let _ = write!(
            out,
            "<tr><td>{}</td><td class=\"v {}\">{}</td><td class=n>{}</td><td class=n>{}</td><td>{}</td><td>{}</td></tr>",
            e(&table.title()),
            class(table.verdict),
            table.verdict.message(),
            count(table.source_rows),
            count(table.target_rows),
            differences(table),
            notes.join("<br>")
        );
    }
    out.push_str("</tbody></table><h2>Keys, constraints, indexes and automatic numbers</h2>");
    let _ = write!(out, "<p>{}.</p>", e(&report.structure_status.message()));
    if report.structure.is_empty() {
        if report.structure_status == StructureStatus::Checked {
            out.push_str("<p>Nothing was lost in the compared tables.</p>");
        }
    } else {
        out.push_str("<ul>");
        for finding in &report.structure {
            let _ = write!(
                out,
                "<li><code>{}</code>: {}</li>",
                e(&finding.table.to_string()),
                e(&finding.message())
            );
        }
        out.push_str("</ul>");
    }
    out.push_str("<h2>Table details</h2>");
    for table in report.tables.iter().filter(|t| !t.columns.is_empty()) {
        html_table(&mut out, report, table);
    }
    out.push_str("<div class=sign><div>Checked by</div><div>Date</div><div>Accepted by</div><div>Date</div></div></body></html>\n");
    out
}

fn html_table(out: &mut String, report: &Report, table: &TableReport) {
    let e = escape;
    let _ = write!(
        out,
        "<h3>{} <span class=\"v {}\">{}</span></h3>",
        e(&table.title()),
        class(table.verdict),
        table.verdict.message()
    );
    let mut facts = Vec::new();
    if !table.key.is_empty() {
        facts.push(format!("Key: {}", e(&table.key.join(", "))));
    }
    facts.push(format!(
        "{}{} rows equal",
        at_least(table),
        grouped(table.counts.equal)
    ));
    let how = how_read(table);
    if !how.is_empty() {
        facts.push(how);
    }
    let _ = write!(out, "<p>{}</p>", facts.join(" · "));
    if table.tolerances != report.tolerances {
        let lines: Vec<String> = table.tolerances.messages().iter().map(|m| e(m)).collect();
        let _ = write!(
            out,
            "<p>This table has its own tolerances: {}</p>",
            if lines.is_empty() {
                "none".to_string()
            } else {
                lines.join("; ")
            }
        );
    }
    out.push_str("<table><thead><tr><th>Column</th><th>Types</th><th>How it was compared</th><th class=n>Changed by tolerances</th><th>Non-NULL, lowest, highest, sum</th></tr></thead><tbody>");
    for column in &table.columns {
        let name = if column.source == column.target {
            e(&column.source)
        } else {
            format!("{} → {}", e(&column.source), e(&column.target))
        };
        let how = if let Some(why) = column.incomparable {
            format!("Not comparable: {}", e(&why.message()))
        } else if column.skipped {
            "Skipped".to_string()
        } else if column.conversions.is_empty() {
            "Exact value".to_string()
        } else {
            column
                .conversions
                .iter()
                .map(|c| e(&c.message()))
                .collect::<Vec<_>>()
                .join("; ")
        };
        let _ = write!(
            out,
            "<tr><td>{name}</td><td>{} → {}</td><td>{how}</td><td class=n>{}</td><td>{}</td></tr>",
            e(&column.source_type),
            e(&column.target_type),
            grouped(column.tolerated),
            totals_text(column.source_totals.as_ref(), column.target_totals.as_ref())
        );
    }
    out.push_str("</tbody></table>");
    if table.examples.is_empty() {
        return;
    }
    let _ = write!(
        out,
        "<p>{} of {}{} differences shown.</p><table><thead><tr><th>Difference</th><th>Row</th><th>Values</th></tr></thead><tbody>",
        grouped(table.examples.len() as u64),
        at_least(table),
        grouped(table.counts.differences())
    );
    for example in &table.examples {
        let (key, cells) = example_text(table, example);
        let cells: Vec<String> = cells.iter().map(|c| e(c)).collect();
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}</td></tr>",
            example.kind.message(),
            e(&key),
            cells.join("<br>")
        );
    }
    out.push_str("</tbody></table>");
}

fn totals_text(a: Option<&Totals>, b: Option<&Totals>) -> String {
    let one = |t: &Totals| {
        [
            t.values.map(grouped),
            t.minimum.clone(),
            t.maximum.clone(),
            t.sum.clone(),
        ]
        .into_iter()
        .flatten()
        .map(|part| escape(&part))
        .collect::<Vec<_>>()
        .join(", ")
    };
    match (a, b) {
        (Some(a), Some(b)) if a == b => one(a),
        (Some(a), Some(b)) => format!("Source: {}<br>Target: {}", one(a), one(b)),
        _ => "Not available".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::report::tests::{matched, report};
    use super::super::report::{CellDifference, ExampleKind};
    use super::*;

    fn with_example(text: &str) -> Report {
        let value = |t: &str| Shown {
            text: Some(t.into()),
            length: t.len() as u64,
            shortened: false,
        };
        let mut table = matched();
        table.key = vec!["id".into()];
        table.counts.changed = 1;
        table.examples = vec![Example {
            kind: ExampleKind::Changed,
            key: vec![value(text)],
            cells: vec![CellDifference {
                column: "note".into(),
                source: Some(value(text)),
                target: Some(value("b")),
                hint: None,
            }],
        }];
        table.conclude();
        report(vec![table])
    }

    #[test]
    fn data_cannot_become_markup_or_formulas() {
        let r = with_example("<img src=x onerror=alert(1)>\u{202e}");
        let page = html(&r);
        assert!(!page.contains("<img"), "{page}");
        assert!(page.contains("&lt;img src=x onerror=alert(1)&gt;\\u{202e}"));
        assert_eq!(csv_cell("=1+1"), "'=1+1");
        assert_eq!(csv_cell("a \"b\", c"), "\"a \"\"b\"\", c\"");
    }

    #[test]
    fn every_verdict_has_its_own_section() {
        let mut stopped = matched();
        stopped.ranges_done = 1;
        stopped.conclude();
        let mut r = with_example("a");
        r.tables.push(stopped);
        r.tables.push(matched());
        r.outcome = r.decide();
        let page = text(&r);
        for heading in ["Different (1)", "Not checked (1)", "Matched (1)"] {
            assert!(page.contains(heading), "{page}");
        }
        assert!(page.starts_with("Differences were found\n"));
        assert!(page.contains("1 of 2 parts were compared"));
    }

    /// Someone repairs the rows a report lists. It has to say when there may be
    /// more of them, wherever it gives a number.
    #[test]
    fn a_table_cut_short_says_its_differences_are_a_minimum() {
        let whole = with_example("a");
        let mut r = whole.clone();
        r.tables[0].ranges_done = 1;
        r.tables[0].not_run = Some(super::super::report::NotRun::Failed {
            message: "connection refused".into(),
        });
        r.tables[0].conclude();
        r.outcome = r.decide();
        assert_eq!(r.tables[0].verdict, Verdict::Different);
        for (name, page) in [("text", text(&r)), ("html", html(&r))] {
            for part in [
                "at least 1 changed",
                "connection refused",
                "Only 1 of 2 parts were compared, so these differences are a minimum",
                "Tables with differences that were not read to the end: 1",
            ] {
                assert!(page.contains(part), "{name}, {part}: {page}");
            }
        }
        assert!(html(&r).contains("1 of at least 1 differences shown"));
        assert!(csv(&r).contains(",1,at least,id,"), "{}", csv(&r));
        assert!(r.to_json().contains("\"counts_are_minimum\": true"));
        assert_eq!(Report::from_json(&r.to_json()).unwrap(), r);
        // Taking the warning out is noticed like any other change.
        let quiet = r.to_json().replace(
            "\"counts_are_minimum\": true",
            "\"counts_are_minimum\": false",
        );
        assert!(Report::from_json(&quiet).is_err());

        for page in [text(&whole), csv(&whole)] {
            assert!(!page.contains("at least"), "{page}");
        }
        assert!(csv(&whole).contains(",1,complete,id,"));
    }

    #[test]
    fn csv_has_a_line_per_table_and_steady_columns() {
        let lines = csv(&report(vec![matched(), matched()]));
        let widths: Vec<usize> = lines.lines().map(|l| l.split(',').count()).collect();
        assert_eq!(widths, [17, 17, 17]);
    }
}
