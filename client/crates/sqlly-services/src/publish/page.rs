//! The published page: one HTML file with its styles, its pictures, the rows
//! of the tables it shows, and one fixed script.
//!
//! The script is a constant and the policy allows it by its hash, so text
//! from a database that did get out of its quotes would still not run. The
//! page may load nothing and send nothing.

use std::fmt::Write as _;
use std::sync::LazyLock;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::build::{Item, Published, Tile, View};
use super::labels::PublishLabels;
use super::spec::{Layout, is_colour};
use crate::notebook::cells::layout::LogoFormat;
use crate::report::RenderOptions;
use crate::report::ReportLabels;
use crate::report::chart::{Aggregate, BarMode, ChartKind, ChartSpec, Orientation};
use crate::report::doc::{Block, MarkdownBlock, TableBlock};
use crate::report::format::{NumberStyle, ValueFormat, cell_number, format_cell, format_number};
use crate::report::html::{fragment, lang, stylesheet};
use crate::report::text::html_escape as esc;

/// A picker lists this many values; a column with more gets a text box.
const MAX_OPTIONS: usize = 200;

/// Line ends as the browser hashes them, whatever the checkout has.
static SCRIPT: LazyLock<String> = LazyLock::new(|| include_str!("report.js").replace("\r\n", "\n"));
const STYLE: &str = include_str!("report.css");

/// The SHA-256 of the page's script, as a policy names it.
pub fn script_hash() -> String {
    base64::engine::general_purpose::STANDARD.encode(Sha256::digest(SCRIPT.as_bytes()))
}

/// The page's Content-Security-Policy. `form` lets the pickers of a live
/// report ask its own server again.
pub fn policy(form: bool) -> String {
    format!(
        "default-src 'none'; img-src data:; style-src 'unsafe-inline'; \
         script-src 'sha256-{}'; base-uri 'none'; form-action {}",
        script_hash(),
        if form { "'self'" } else { "'none'" }
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickerInput {
    /// `text`, `number`, `date` or `datetime-local`.
    Field(String),
    /// Value and label of each choice.
    Choice(Vec<(String, String)>),
    Many(Vec<(String, String)>),
    Range,
}

/// A parameter the viewer of a live report may change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picker {
    pub name: String,
    pub label: String,
    pub input: PickerInput,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
}

/// What a live report adds to the page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LivePage {
    pub pickers: Vec<Picker>,
    /// Sent back with the pickers, unseen.
    pub hidden: Vec<(String, String)>,
    /// Where the pickers are, for a page that may not send a form itself.
    pub change: Option<String>,
}

/// A form field name for a parameter, apart from the server's own fields.
pub fn field_name(parameter: &str) -> String {
    format!("p.{parameter}")
}

pub fn render(
    report: &Published,
    live: Option<&LivePage>,
    labels: &PublishLabels,
    options: &RenderOptions,
) -> String {
    let mut page = Page {
        report,
        labels,
        options,
        out: String::new(),
        figure: 0,
        kpis: Vec::new(),
        charts: Vec::new(),
        tables: Vec::new(),
    };
    page.write(live);
    page.out
}

/// The shown tables as data, with their takeaways: what the page holds and
/// nothing more.
pub fn data(report: &Published) -> Value {
    let results: Vec<Value> = report
        .items
        .iter()
        .filter_map(|item| {
            let View::Table(table) = &item.view else {
                return None;
            };
            let names: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
            let rows: Vec<Vec<String>> = (0..table.rows.len())
                .map(|row| (0..names.len()).map(|i| cell_text(table, row, i)).collect())
                .collect();
            Some(json!({
                "title": item.title, "takeaway": item.takeaway,
                "columns": names, "rows": rows, "total_rows": table.source_rows(),
            }))
        })
        .collect();
    json!({"title": report.title, "data_from": report.as_of, "results": results})
}

/// A shown table, and the query cell its rows came from.
type Shown<'a> = (Option<&'a str>, &'a TableBlock);

struct Page<'a> {
    report: &'a Published,
    labels: &'a PublishLabels,
    options: &'a RenderOptions,
    out: String,
    figure: usize,
    kpis: Vec<Value>,
    charts: Vec<Value>,
    tables: Vec<Shown<'a>>,
}

impl<'a> Page<'a> {
    fn write(&mut self, live: Option<&LivePage>) {
        let report = self.report;
        self.tables = report
            .items
            .iter()
            .filter_map(|item| match &item.view {
                View::Table(table) => Some((item.source.as_deref(), table)),
                _ => None,
            })
            .collect();
        let _ = writeln!(
            self.out,
            "<!DOCTYPE html>\n<html lang=\"{}\">\n<head>\n<meta charset=\"utf-8\">\n\
             <meta http-equiv=\"Content-Security-Policy\" content=\"{}\">\n\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
             <meta name=\"referrer\" content=\"same-origin\">\n\
             <meta name=\"color-scheme\" content=\"light dark\">\n<title>{}</title>\n<style>",
            esc(&lang(&self.options.language)),
            esc(&policy(live.is_some_and(|l| !l.pickers.is_empty()))),
            esc(&report.title),
        );
        self.out.push_str(&stylesheet());
        self.out.push_str(STYLE);
        if let Some(accent) = report.brand.accent.as_deref().filter(|a| is_colour(a)) {
            let _ = writeln!(self.out, ":root{{--brand:{accent}}}");
        }
        self.out.push_str("</style>\n</head>\n<body>\n");
        self.cover(live);
        if !report.filters.is_empty() {
            self.filters();
        }
        self.out.push_str("<main>\n");
        match report.layout {
            Layout::Document => {
                for item in &report.items {
                    self.item(item);
                }
            }
            Layout::Executive => {
                let (kpis, rest): (Vec<&Item>, Vec<&Item>) = report
                    .items
                    .iter()
                    .partition(|i| matches!(i.view, View::Kpis(_)));
                if !kpis.is_empty() {
                    let _ = writeln!(
                        self.out,
                        "<section class=\"summary\" aria-label=\"{}\">",
                        esc(&self.labels.summary)
                    );
                    kpis.into_iter().for_each(|item| self.item(item));
                    self.out.push_str("</section>\n");
                }
                rest.into_iter().for_each(|item| self.item(item));
            }
        }
        self.out.push_str("</main>\n");
        let data = self.data();
        // `<` is the only character that can end or change a script element.
        let data = data.to_string().replace('<', "\\u003c");
        let _ = writeln!(
            self.out,
            "<script type=\"application/json\" id=\"report-data\">{data}</script>\n\
             <script>{}</script>\n</body>\n</html>",
            SCRIPT.as_str()
        );
    }

    fn cover(&mut self, live: Option<&LivePage>) {
        let report = self.report;
        self.out.push_str("<header class=\"cover\">\n");
        let brand = report.brand.name.trim();
        let logo = report.brand.logo.as_ref().and_then(|logo| {
            let kind = match logo.format {
                LogoFormat::Png => "png",
                LogoFormat::Svg => "svg+xml",
            };
            let data = base64::engine::general_purpose::STANDARD.encode(logo.bytes()?);
            Some(format!(
                "<img class=\"logo\" alt=\"{}\" src=\"data:image/{kind};base64,{data}\">",
                esc(&logo.alt)
            ))
        });
        if logo.is_some() || !brand.is_empty() {
            let _ = writeln!(
                self.out,
                "<p class=\"brand\">{}<span>{}</span></p>",
                logo.unwrap_or_default(),
                esc(brand)
            );
        }
        let _ = writeln!(self.out, "<h1>{}</h1>", esc(&report.title));
        match report.as_of {
            Some(at) => {
                let time = format!(
                    "<time datetime=\"{}\">{}</time>",
                    at.to_rfc3339(),
                    at.format("%Y-%m-%d %H:%M UTC")
                );
                let line = ReportLabels::fill(&esc(&self.labels.data_from), &[("time", &time)]);
                let _ = writeln!(
                    self.out,
                    "<p class=\"age\">{line} <span id=\"age\"></span></p>"
                );
            }
            None => {
                let _ = writeln!(
                    self.out,
                    "<p class=\"age\">{}</p>",
                    esc(&self.labels.data_age_unknown)
                );
            }
        }
        match live.filter(|l| !l.pickers.is_empty()) {
            Some(live) => self.pickers(live),
            None if !report.parameters.is_empty() => {
                self.out.push_str("<dl class=\"meta\">\n");
                for p in &report.parameters {
                    let _ = writeln!(
                        self.out,
                        "<div><dt>{}</dt><dd>{}</dd></div>",
                        esc(&p.label),
                        esc(&p.value)
                    );
                }
                self.out.push_str("</dl>\n");
            }
            None => {}
        }
        if let Some(address) = live.and_then(|l| l.change.as_deref()) {
            let _ = writeln!(
                self.out,
                "<p><a href=\"{}\">{}</a></p>",
                esc(address),
                esc(&self.labels.change)
            );
        }
        self.out.push_str("</header>\n");
    }

    fn pickers(&mut self, live: &LivePage) {
        self.out
            .push_str("<form class=\"pickers\" method=\"get\">\n");
        for (name, value) in &live.hidden {
            let _ = writeln!(
                self.out,
                "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
                esc(name),
                esc(value)
            );
        }
        for picker in &live.pickers {
            let name = esc(&field_name(&picker.name));
            let first = picker
                .values
                .first()
                .map(String::as_str)
                .unwrap_or_default();
            let label = esc(&picker.label);
            let html = match &picker.input {
                PickerInput::Field(kind) => format!(
                    "<label>{label}<input type=\"{kind}\" name=\"{name}\" value=\"{}\"{}></label>",
                    esc(first),
                    if kind == "number" {
                        " step=\"any\""
                    } else {
                        ""
                    }
                ),
                PickerInput::Choice(choices) | PickerInput::Many(choices) => {
                    let many = matches!(picker.input, PickerInput::Many(_));
                    let options: String = choices
                        .iter()
                        .map(|(value, text)| {
                            format!(
                                "<option value=\"{}\"{}>{}</option>",
                                esc(value),
                                if picker.values.contains(value) {
                                    " selected"
                                } else {
                                    ""
                                },
                                esc(text)
                            )
                        })
                        .collect();
                    // Without it the browser would show the first choice as
                    // if it were the one in use.
                    let blank = !many && !choices.iter().any(|(v, _)| picker.values.contains(v));
                    let options = if blank {
                        format!("<option value=\"\" selected></option>{options}")
                    } else {
                        options
                    };
                    let many = if many { " multiple size=\"4\"" } else { "" };
                    format!(
                        "<label>{label}<select name=\"{name}\"{many}>{options}</select></label>"
                    )
                }
                PickerInput::Range => {
                    let last = picker.values.get(1).map(String::as_str).unwrap_or_default();
                    format!(
                        "<fieldset><legend>{label}</legend>\
                         <label>{}<input type=\"date\" name=\"{name}\" value=\"{}\"></label>\
                         <label>{}<input type=\"date\" name=\"{name}\" value=\"{}\"></label></fieldset>",
                        esc(&self.labels.from),
                        esc(first),
                        esc(&self.labels.to),
                        esc(last)
                    )
                }
            };
            self.out.push_str(&html);
            self.out.push('\n');
        }
        let _ = writeln!(
            self.out,
            "<button type=\"submit\">{}</button>\n</form>",
            esc(&self.labels.apply)
        );
    }

    /// Hidden until the script fills it, so nobody meets a control that does
    /// nothing.
    fn filters(&mut self) {
        let _ = writeln!(
            self.out,
            "<form id=\"filters\" class=\"pickers\" aria-label=\"{}\" hidden></form>\n\
             <noscript><p class=\"note\">{}</p></noscript>",
            esc(&self.labels.filters),
            esc(&self.labels.needs_script)
        );
    }

    fn fragment(&mut self, block: Block) {
        let (html, figure) = fragment(vec![block], self.options, self.figure);
        self.figure = figure;
        self.out.push_str(&html);
    }

    fn item(&mut self, item: &'a Item) {
        self.out.push_str("<section class=\"result\">\n");
        if !item.title.is_empty() && !matches!(item.view, View::Kpis(_)) {
            let _ = writeln!(self.out, "<h2>{}</h2>", esc(&item.title));
        }
        let beside = item.takeaway.is_some();
        if beside {
            self.out.push_str("<div class=\"beside\"><div>\n");
        }
        match &item.view {
            View::Markdown(source) => self.fragment(Block::Markdown(MarkdownBlock {
                source: source.clone(),
            })),
            View::Table(table) => {
                let _ = writeln!(self.out, "<div data-table>");
                for (said, note) in [
                    (item.unpivoted, &self.labels.not_pivoted),
                    (item.unsorted, &self.labels.not_sorted),
                ] {
                    if said {
                        let _ = writeln!(self.out, "<p class=\"note\">{}</p>", esc(note));
                    }
                }
                self.fragment(Block::Table(table.clone()));
                self.out
                    .push_str("<p class=\"note status\" role=\"status\"></p>\n");
                self.status();
            }
            View::Chart(chart) => {
                self.charts.push(self.chart_link(item, &chart.spec));
                self.out.push_str("<div data-chart>\n");
                self.fragment(Block::Chart(chart.clone()));
                self.status();
            }
            View::Kpis(tiles) => {
                self.out.push_str("<div class=\"tiles\">\n");
                for tile in tiles {
                    self.kpis.push(self.kpi_link(item, tile));
                    self.out.push_str("<div data-kpi>\n");
                    self.fragment(Block::Kpi(tile.block.clone()));
                    self.status();
                }
                self.out.push_str("</div>\n");
            }
        }
        if let Some(text) = &item.takeaway {
            let _ = writeln!(
                self.out,
                "</div>\n<aside class=\"takeaway\"><p class=\"callout-kind\">{}</p><p>{}</p>\
                 <p class=\"note still\" hidden>{}</p></aside></div>",
                esc(&self.labels.takeaway),
                esc(text).replace('\n', "<br>"),
                esc(&self.labels.not_filtered)
            );
        }
        self.out.push_str("</section>\n");
    }

    /// The line the script fills when this figure cannot follow the filters,
    /// and the end of its box.
    fn status(&mut self) {
        let _ = writeln!(
            self.out,
            "<p class=\"note still\" hidden>{}</p></div>",
            esc(&self.labels.not_filtered)
        );
    }

    /// The first complete shown table from the same query with every column.
    fn table_with(&self, item: &Item, columns: &[&str]) -> Option<(usize, Vec<usize>)> {
        let source = item.source.as_deref()?;
        self.tables
            .iter()
            .enumerate()
            .filter(|(_, (from, table))| {
                *from == Some(source)
                    && table.completeness.is_complete()
                    && table.source_rows() == table.rows.len() as u64
            })
            .find_map(|(n, (_, table))| {
                let found: Option<Vec<usize>> =
                    columns.iter().map(|c| table.column_index(c)).collect();
                Some((n, found?))
            })
    }

    /// How the script computes this KPI again, or null when it cannot.
    fn kpi_link(&self, item: &Item, tile: &Tile) -> Value {
        let link = || {
            let live = tile.live.as_ref()?;
            let columns: Vec<&str> = live.column.as_deref().into_iter().collect();
            let (table, found) = self.table_with(item, &columns)?;
            Some(json!({
                "t": table,
                "c": found.first(),
                "a": live.aggregate,
                "f": number_format(&tile.block.format)?,
            }))
        };
        link().unwrap_or(Value::Null)
    }

    /// How the script draws this chart again, or null when it cannot.
    fn chart_link(&self, item: &Item, spec: &ChartSpec) -> Value {
        let link = || {
            let kind = match spec.kind {
                ChartKind::Bar => "bar",
                ChartKind::Line => "line",
                ChartKind::Area => "area",
                _ => return None,
            };
            let aggregate = match spec.aggregate {
                Aggregate::None | Aggregate::Sum => "sum",
                Aggregate::Avg => "avg",
                Aggregate::Count => "count_non_null",
                Aggregate::Min => "min",
                Aggregate::Max => "max",
                Aggregate::CountDistinct | Aggregate::Median => return None,
            };
            let plain = spec.series.is_none()
                && spec.size.is_none()
                && spec.color.is_none()
                && spec.top_n.is_none()
                && spec.date_grain.is_none()
                && spec.anomaly_band.is_none()
                && spec.reference_lines.is_empty()
                && spec.annotations.is_empty()
                && spec.bar_mode == BarMode::Grouped
                && spec.orientation == Orientation::Vertical
                && spec.y.iter().all(|y| y.aggregate.is_none());
            if !plain || spec.y.is_empty() {
                return None;
            }
            let mut columns = vec![spec.x.as_ref()?.column.as_str()];
            columns.extend(spec.y.iter().map(|y| y.column.as_str()));
            let (table, found) = self.table_with(item, &columns)?;
            let names: Vec<&str> = spec.y.iter().map(|y| y.label()).collect();
            Some(json!({
                "t": table,
                "k": kind,
                "a": aggregate,
                "x": found[0],
                "y": found[1..],
                "n": names,
                "f": number_format(&spec.y_axis.format),
            }))
        };
        link().unwrap_or(Value::Null)
    }

    /// The rows of the shown tables, column by column, and the pickers. Only
    /// columns a picker, chart or KPI reads are written a second time.
    fn data(&self) -> Value {
        let as_of = self
            .report
            .as_of
            .map(|t: DateTime<Utc>| t.timestamp_millis());
        let labels = self.labels;
        let words = json!({
            "all": labels.all, "from": labels.from, "to": labels.to,
            "contains": labels.contains, "clear": labels.clear,
            "match": labels.rows_match, "none": labels.no_match,
            "minutes": labels.age_minutes, "hours": labels.age_hours, "days": labels.age_days,
        });
        if self.report.filters.is_empty() {
            return json!({"asOf": as_of, "words": words, "filters": []});
        }
        let mut wanted: Vec<Vec<usize>> = vec![Vec::new(); self.tables.len()];
        for link in self.kpis.iter().chain(&self.charts) {
            let Some(table) = link["t"].as_u64() else {
                continue;
            };
            let listed = link["y"].as_array().into_iter().flatten();
            let columns = listed.chain([&link["c"], &link["x"]]);
            wanted[table as usize].extend(columns.filter_map(Value::as_u64).map(|n| n as usize));
        }
        let filters: Vec<Value> = self.report.filters.iter().map(|f| self.filter(f)).collect();
        for filter in &self.report.filters {
            for (n, (_, table)) in self.tables.iter().enumerate() {
                wanted[n].extend(table.column_index(filter));
            }
        }
        let tables: Vec<Value> = self
            .tables
            .iter()
            .zip(&wanted)
            .map(|((_, table), wanted)| {
                let filter: Vec<Option<usize>> = self
                    .report
                    .filters
                    .iter()
                    .map(|f| table.column_index(f))
                    .collect();
                let columns: Vec<Value> = (0..table.columns.len())
                    .map(|i| {
                        if wanted.contains(&i) {
                            column(table, i)
                        } else {
                            Value::Null
                        }
                    })
                    .collect();
                json!({"rows": table.rows.len(), "f": filter, "c": columns})
            })
            .collect();
        json!({
            "asOf": as_of, "words": words, "filters": filters,
            "tables": tables, "kpis": self.kpis, "charts": self.charts,
        })
    }

    fn filter(&self, name: &str) -> Value {
        let mut options: Vec<String> = Vec::new();
        let mut dates = true;
        for (_, table) in &self.tables {
            let Some(i) = table.column_index(name) else {
                continue;
            };
            dates &= table.columns[i].kind().is_temporal();
            options.extend((0..table.rows.len()).map(|row| cell_text(table, row, i)));
        }
        options.sort();
        options.dedup();
        dates &= options.iter().all(|t| t.is_empty() || is_iso_date(t));
        let kind = if dates {
            "date"
        } else if options.len() > MAX_OPTIONS {
            "text"
        } else {
            "choice"
        };
        if kind != "choice" {
            options.clear();
        }
        json!({"n": name, "k": kind, "o": options})
    }
}

fn is_iso_date(text: &str) -> bool {
    text.get(..10)
        .is_some_and(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok())
}

fn cell_text(table: &TableBlock, row: usize, i: usize) -> String {
    let column = &table.columns[i];
    table.rows[row].get(i).map_or_else(String::new, |v| {
        format_cell(v, column.kind(), &column.format)
    })
}

/// One column as text, and as numbers when it holds numbers.
fn column(table: &TableBlock, i: usize) -> Value {
    let kind = table.columns[i].kind();
    let text: Vec<String> = (0..table.rows.len())
        .map(|row| cell_text(table, row, i))
        .collect();
    let numbers = kind.is_numeric().then(|| {
        table
            .rows
            .iter()
            .map(|row| row.get(i).and_then(|v| cell_number(v, kind)))
            .collect::<Vec<Option<f64>>>()
    });
    json!({"s": text, "v": numbers})
}

/// `format` as the script can apply it: what stands before and after the
/// digits is read off a formatted zero, so both write numbers alike.
fn number_format(format: &ValueFormat) -> Option<Value> {
    let scale = match format.style {
        NumberStyle::Plain | NumberStyle::Currency => 1,
        NumberStyle::Percent => 100,
        NumberStyle::Compact => return None,
    };
    let zero = format_number(0.0, format);
    let first = zero.find('0')?;
    let last = zero.rfind('0')?;
    let around = format!("{}{}", &zero[..first], &zero[last + 1..]);
    if around.contains(|c: char| c.is_ascii_digit())
        || zero[first..=last].contains(char::is_alphabetic)
    {
        return None;
    }
    Some(json!({
        "d": format.decimals, "g": format.thousands, "m": scale,
        "a": &zero[..first], "z": &zero[last + 1..],
    }))
}
