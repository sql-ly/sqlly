//! From a `render` instruction and a result to something that can be drawn.
//!
//! [`RenderSpec`] is what the query asked for, [`build`] applies the data
//! model of the `render` operator (an x column, series columns, y columns;
//! arrays from `make-series` are expanded) and returns a [`KustoChart`]:
//! named series of points, lanes of spans, slices, or card values. Axis
//! ticks, stacking and treemap rectangles are here too, so a painter only
//! maps numbers to pixels. Times are milliseconds since 1970 in UTC.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Datelike as _, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlly_core::{CellValue, ResultColumn, ResultVisualization};

use crate::RawTable;

/// Series drawn at most; the rest are counted in [`ChartNote`].
pub const MAX_SERIES: usize = 60;
/// Categories of a bar or column chart drawn at most.
pub const MAX_CATEGORIES: usize = 400;
pub const MAX_SLICES: usize = 60;
/// Points kept over all series.
pub const MAX_POINTS: usize = 500_000;
pub const MAX_LANES: usize = 500;
/// `render … with (ysplit=panels)` draws at most this many panels.
pub const MAX_PANELS: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderKind {
    /// `timechart`: a line over the first datetime column.
    #[default]
    Time,
    Anomaly,
    Line,
    Area,
    /// Horizontal bars.
    Bar,
    Column,
    Scatter,
    Pie,
    Treemap,
    Ladder,
    TimePivot,
    Card,
    /// `pivotchart`: the results grid's Pivot tab.
    Pivot,
    /// `kind=map`: the results map.
    Map,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stacking {
    #[default]
    None,
    Stacked,
    Stacked100,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YSplit {
    #[default]
    None,
    /// One y scale per series.
    Axes,
    /// One chart per series, at most [`MAX_PANELS`].
    Panels,
}

/// The chart a query asked for. Column references are names, so a saved
/// spec survives a reordered `project`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RenderSpec {
    pub kind: RenderKind,
    pub title: Option<String>,
    pub x_title: Option<String>,
    pub y_title: Option<String>,
    pub x_column: Option<String>,
    pub y_columns: Vec<String>,
    pub series: Vec<String>,
    pub anomaly_columns: Vec<String>,
    pub stacking: Stacking,
    pub split: YSplit,
    pub accumulate: bool,
    pub hide_legend: bool,
    pub x_log: bool,
    pub y_log: bool,
    pub y_min: Option<f64>,
    pub y_max: Option<f64>,
}

impl RenderSpec {
    pub fn new(kind: RenderKind) -> Self {
        Self {
            kind,
            ..Self::default()
        }
    }

    /// `None` when the query asked for a plain table or for a visualization
    /// this version does not know.
    pub fn from_visualization(wanted: &ResultVisualization) -> Option<Self> {
        let raw: serde_json::Value = serde_json::from_str(&wanted.raw_json).unwrap_or_default();
        let field = |name: &str| {
            raw.as_object()?
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value)
        };
        let string = |name: &str| {
            field(name)?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        // The service writes an unset limit as "NaN".
        let number = |name: &str| {
            let value = field(name)?;
            value
                .as_f64()
                .or_else(|| value.as_str()?.trim().parse().ok())
                .filter(|n: &f64| n.is_finite())
        };
        let list = |name: &str| -> Vec<String> {
            match field(name) {
                Some(serde_json::Value::String(s)) => s
                    .split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect(),
                Some(serde_json::Value::Array(items)) => items
                    .iter()
                    .filter_map(|i| i.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            }
        };
        let mode = wanted.mode.as_deref().unwrap_or("").to_ascii_lowercase();
        let mut stacking = match mode.as_str() {
            "stacked" => Stacking::Stacked,
            "stacked100" => Stacking::Stacked100,
            _ => Stacking::None,
        };
        let kind = match wanted.kind.to_ascii_lowercase().as_str() {
            "scatterchart" | "piechart" if mode == "map" => RenderKind::Map,
            "timechart" => RenderKind::Time,
            "anomalychart" => RenderKind::Anomaly,
            "linechart" => RenderKind::Line,
            "areachart" => RenderKind::Area,
            "stackedareachart" => {
                if stacking == Stacking::None {
                    stacking = Stacking::Stacked;
                }
                RenderKind::Area
            }
            "barchart" => RenderKind::Bar,
            "columnchart" => RenderKind::Column,
            "scatterchart" => RenderKind::Scatter,
            "piechart" => RenderKind::Pie,
            "treemap" => RenderKind::Treemap,
            "ladderchart" => RenderKind::Ladder,
            "timepivot" | "timeline" => RenderKind::TimePivot,
            "card" => RenderKind::Card,
            "pivotchart" => RenderKind::Pivot,
            _ => return None,
        };
        Some(Self {
            kind,
            title: wanted.title.clone(),
            x_title: string("XTitle"),
            y_title: string("YTitle"),
            x_column: wanted.x_column.clone(),
            y_columns: wanted.y_columns.clone(),
            series: wanted.series.clone(),
            anomaly_columns: list("AnomalyColumns"),
            stacking,
            split: match string("YSplit").map(|s| s.to_ascii_lowercase()).as_deref() {
                Some("axes") => YSplit::Axes,
                Some("panels") => YSplit::Panels,
                _ => YSplit::None,
            },
            accumulate: field("Accumulate").is_some_and(|v| {
                v.as_bool()
                    .unwrap_or_else(|| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("true")))
            }),
            hide_legend: string("Legend").is_some_and(|s| s.eq_ignore_ascii_case("hidden")),
            x_log: string("XAxis").is_some_and(|s| s.eq_ignore_ascii_case("log")),
            y_log: string("YAxis").is_some_and(|s| s.eq_ignore_ascii_case("log")),
            y_min: number("Ymin"),
            y_max: number("Ymax"),
        })
    }
}

/// Why nothing can be drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChartProblem {
    NoRows,
    /// The chart needs a datetime column (or an array of them).
    NoTimeColumn,
    NoNumericColumn,
    /// A ladder needs a start and an end in its last two columns.
    NoStartAndEnd,
    /// `with (…)` names a column the result does not have.
    MissingColumn(String),
    /// Every value to plot was null, not a number, or not a time.
    NothingToPlot,
    /// Pivot and map have their own views.
    OtherView(RenderKind),
}

/// Something the drawing leaves out or adds up. Always shown with the chart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChartNote {
    SeriesNotShown(usize),
    CategoriesNotShown(usize),
    SlicesNotShown(usize),
    LanesNotShown(usize),
    PointsNotShown,
    /// Dots of a scatter chart left out, evenly over each series.
    DotsNotShown(usize),
    /// Rows without a usable time, or a slice that is not above zero.
    RowsSkipped(usize),
    /// Several rows had the same category and series and were added up.
    RowsAddedUp,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Category {
    Text(String),
    Time(f64),
}

#[derive(Clone, Debug, PartialEq)]
pub enum XAxis {
    Time,
    Number,
    /// A point's x is an index into these.
    Categories(Vec<Category>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    /// May be empty when the series value is an empty string.
    pub name: String,
    /// `(x, y)`; `None` is a gap.
    pub points: Vec<(f64, Option<f64>)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anomaly {
    /// Index into [`Points::series`].
    pub series: usize,
    pub x: f64,
    pub y: f64,
    pub up: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Points {
    pub axis: XAxis,
    pub series: Vec<Series>,
    pub anomalies: Vec<Anomaly>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Slice {
    pub label: String,
    pub value: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub start: f64,
    pub end: f64,
    /// Index into the rows given to [`build`].
    pub row: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lane {
    pub label: String,
    pub depth: usize,
    /// Lanes below this one, directly after it, at a greater depth.
    pub has_children: bool,
    /// A parent lane holds the spans of all its children.
    pub spans: Vec<Span>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Timeline {
    pub lanes: Vec<Lane>,
    pub min: f64,
    pub max: f64,
    /// The axis is time; otherwise plain numbers.
    pub is_time: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChartBody {
    Points(Points),
    Timeline(Timeline),
    Slices(Vec<Slice>),
    /// Column name and value of the first row.
    Card(Vec<(String, String)>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct KustoChart {
    pub spec: RenderSpec,
    pub body: ChartBody,
    pub notes: Vec<ChartNote>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Time,
    Number,
    Array,
    Other,
}

fn shape(column: &ResultColumn) -> Shape {
    match column.data_type.trim().to_ascii_lowercase().as_str() {
        "datetime" | "date" => Shape::Time,
        "int" | "long" | "real" | "decimal" | "double" => Shape::Number,
        "dynamic" => Shape::Array,
        _ => Shape::Other,
    }
}

/// Milliseconds since 1970 of Kusto datetime text.
pub fn time_ms(text: &str) -> Option<f64> {
    let text = text.trim();
    let instant = DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
                .iter()
                .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
                .or_else(|| {
                    NaiveDate::parse_from_str(text, "%Y-%m-%d")
                        .ok()?
                        .and_hms_opt(0, 0, 0)
                })
                .map(|t| t.and_utc())
        })?;
    Some(instant.timestamp_micros() as f64 / 1000.0)
}

fn cell_time(cell: Option<&CellValue>) -> Option<f64> {
    match cell? {
        CellValue::String(s) => time_ms(s),
        _ => None,
    }
}

fn cell_number(cell: Option<&CellValue>) -> Option<f64> {
    match cell? {
        CellValue::I64(n) => Some(*n as f64),
        CellValue::F64(f) => Some(*f),
        CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n: &f64| n.is_finite())
}

fn cell_text(cell: Option<&CellValue>) -> String {
    match cell {
        Some(CellValue::String(s)) => s.clone(),
        Some(CellValue::I64(n)) => n.to_string(),
        Some(CellValue::F64(f)) => f.to_string(),
        Some(CellValue::Bool(b)) => b.to_string(),
        Some(CellValue::Null | CellValue::Bytes(_)) | None => String::new(),
    }
}

fn cell_array(cell: Option<&CellValue>) -> Option<Vec<serde_json::Value>> {
    match cell? {
        CellValue::String(s) if s.trim_start().starts_with('[') => serde_json::from_str(s).ok(),
        _ => None,
    }
}

fn json_number(value: &serde_json::Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
}

fn json_time(value: &serde_json::Value) -> Option<f64> {
    time_ms(value.as_str()?)
}

/// What the arrays of a dynamic column hold, judged by the first array with
/// a value in it. `None` when the column holds no arrays of times or
/// numbers.
fn array_shape(rows: &[Vec<CellValue>], column: usize) -> Option<Shape> {
    rows.iter().take(1_000).find_map(|row| {
        let first = cell_array(row.get(column))?
            .into_iter()
            .find(|v| !v.is_null())?;
        if json_time(&first).is_some() {
            Some(Shape::Time)
        } else if json_number(&first).is_some() {
            Some(Shape::Number)
        } else {
            None
        }
    })
}

fn find(columns: &[ResultColumn], name: &str) -> Result<usize, ChartProblem> {
    columns
        .iter()
        .position(|c| c.name == name)
        .or_else(|| {
            columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(name))
        })
        .ok_or_else(|| ChartProblem::MissingColumn(name.to_string()))
}

fn find_all(columns: &[ResultColumn], names: &[String]) -> Result<Vec<usize>, ChartProblem> {
    names.iter().map(|name| find(columns, name)).collect()
}

/// Turn a result into the chart `spec` asks for.
pub fn build(
    spec: &RenderSpec,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
) -> Result<KustoChart, ChartProblem> {
    if rows.is_empty() || columns.is_empty() {
        return Err(ChartProblem::NoRows);
    }
    let mut notes = Vec::new();
    let body = match spec.kind {
        RenderKind::Pivot | RenderKind::Map => return Err(ChartProblem::OtherView(spec.kind)),
        RenderKind::Card => ChartBody::Card(
            columns
                .iter()
                .enumerate()
                .map(|(i, c)| (c.name.clone(), cell_text(rows[0].get(i))))
                .collect(),
        ),
        RenderKind::Pie | RenderKind::Treemap => {
            ChartBody::Slices(slices(spec, columns, rows, &mut notes)?)
        }
        RenderKind::Ladder => ChartBody::Timeline(ladder(spec, columns, rows, &mut notes)?),
        RenderKind::TimePivot => {
            let slices = match find_all(columns, &spec.series)? {
                named if !named.is_empty() => named,
                _ => columns
                    .iter()
                    .position(|c| shape(c) == Shape::Other)
                    .into_iter()
                    .collect(),
            };
            let (timeline, more) = time_pivot(columns, rows, &slices)?;
            notes.extend(more);
            ChartBody::Timeline(timeline)
        }
        _ => ChartBody::Points(points(spec, columns, rows, &mut notes)?),
    };
    Ok(KustoChart {
        spec: spec.clone(),
        body,
        notes,
    })
}

/// The x column and what it holds; `true` when each cell is an array.
fn x_column(
    spec: &RenderSpec,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
) -> Result<(usize, Shape, bool), ChartProblem> {
    let describe = |index: usize| match shape(&columns[index]) {
        Shape::Array => array_shape(rows, index).map(|s| (index, s, true)),
        s => Some((index, s, false)),
    };
    let time_only = matches!(spec.kind, RenderKind::Time | RenderKind::Anomaly);
    if let Some(name) = &spec.x_column {
        let index = find(columns, name)?;
        let found = describe(index).unwrap_or((index, Shape::Other, false));
        if time_only && found.1 == Shape::Other {
            return Err(ChartProblem::NoTimeColumn);
        }
        return Ok(found);
    }
    let taken: Vec<usize> = spec
        .series
        .iter()
        .chain(&spec.y_columns)
        .chain(&spec.anomaly_columns)
        .filter_map(|name| find(columns, name).ok())
        .collect();
    let free: Vec<_> = (0..columns.len())
        .filter(|i| !taken.contains(i))
        .filter_map(describe)
        .collect();
    let first = |wanted: Shape| free.iter().copied().find(|(_, s, _)| *s == wanted);
    if time_only {
        return first(Shape::Time).ok_or(ChartProblem::NoTimeColumn);
    }
    if matches!(spec.kind, RenderKind::Bar | RenderKind::Column) {
        return free
            .first()
            .copied()
            .or_else(|| (0..columns.len()).find_map(describe))
            .ok_or(ChartProblem::NothingToPlot);
    }
    let numbers = free.iter().filter(|f| f.1 == Shape::Number).count();
    let more_than_x = numbers > 1 || !spec.y_columns.is_empty();
    first(Shape::Time)
        .or_else(|| first(Shape::Number).filter(|_| more_than_x))
        .or_else(|| free.first().copied())
        .ok_or(ChartProblem::NothingToPlot)
}

enum X {
    At(f64),
    Label(Category),
}

fn points(
    spec: &RenderSpec,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    notes: &mut Vec<ChartNote>,
) -> Result<Points, ChartProblem> {
    let (x, x_shape, arrays) = x_column(spec, columns, rows)?;
    let series_columns = find_all(columns, &spec.series)?;
    let named_y = find_all(columns, &spec.y_columns)?;
    let mut flags = find_all(columns, &spec.anomaly_columns)?;
    if flags.is_empty() && spec.kind == RenderKind::Anomaly {
        flags = anomaly_columns(columns, rows);
    }
    let plots = |i: usize| match shape(&columns[i]) {
        Shape::Number => !arrays,
        Shape::Array => arrays && array_shape(rows, i) == Some(Shape::Number),
        _ => false,
    };
    let ys: Vec<usize> = if named_y.is_empty() {
        (0..columns.len())
            .filter(|i| *i != x && !series_columns.contains(i) && !flags.contains(i) && plots(*i))
            .collect()
    } else {
        named_y
    };
    if ys.is_empty() {
        return Err(ChartProblem::NoNumericColumn);
    }
    let group: Vec<usize> = if spec.series.is_empty() {
        (0..columns.len())
            .filter(|i| *i != x && !ys.contains(i) && !flags.contains(i))
            .filter(|i| shape(&columns[*i]) == Shape::Other)
            .collect()
    } else {
        series_columns
    };
    let bars = matches!(spec.kind, RenderKind::Bar | RenderKind::Column);
    let categorical = bars || x_shape == Shape::Other;

    let mut categories: Vec<Category> = Vec::new();
    let mut category_at: HashMap<String, usize> = HashMap::new();
    let mut names: HashMap<(String, usize), usize> = HashMap::new();
    let mut series: Vec<Series> = Vec::new();
    let mut anomalies = Vec::new();
    let (mut skipped, mut kept, mut points_cut) = (0usize, 0usize, false);
    let mut dropped_series = std::collections::HashSet::new();
    let mut dropped_categories = std::collections::HashSet::new();

    for row in rows {
        let label = group
            .iter()
            .map(|i| cell_text(row.get(*i)))
            .collect::<Vec<_>>()
            .join(", ");
        let xs: Vec<Option<X>> = if arrays {
            cell_array(row.get(x))
                .unwrap_or_default()
                .iter()
                .map(|v| match x_shape {
                    Shape::Time => json_time(v).map(X::At),
                    _ => json_number(v).map(X::At),
                })
                .collect()
        } else {
            let cell = row.get(x);
            vec![match x_shape {
                Shape::Time => cell_time(cell).map(X::At),
                Shape::Number => cell_number(cell).map(X::At),
                _ => Some(X::Label(Category::Text(cell_text(cell)))),
            }]
        };
        if xs.iter().all(Option::is_none) {
            skipped += 1;
            continue;
        }
        let positions: Vec<Option<f64>> = xs
            .into_iter()
            .map(|x| {
                let category = match x? {
                    X::At(at) if !categorical => return Some(at),
                    X::At(at) if x_shape == Shape::Time => Category::Time(at),
                    X::At(at) => Category::Text(at.to_string()),
                    X::Label(category) => category,
                };
                let key = match &category {
                    Category::Text(text) => text.clone(),
                    Category::Time(at) => at.to_string(),
                };
                if let Some(at) = category_at.get(&key) {
                    return Some(*at as f64);
                }
                if categories.len() >= MAX_CATEGORIES {
                    dropped_categories.insert(key);
                    return None;
                }
                category_at.insert(key, categories.len());
                categories.push(category);
                Some((categories.len() - 1) as f64)
            })
            .collect();
        let values = |column: usize| -> Vec<Option<f64>> {
            if arrays {
                cell_array(row.get(column))
                    .unwrap_or_default()
                    .iter()
                    .map(json_number)
                    .collect()
            } else {
                vec![cell_number(row.get(column))]
            }
        };
        let row_flags: Vec<Vec<Option<f64>>> = flags.iter().map(|f| values(*f)).collect();
        for (y_index, y) in ys.iter().enumerate() {
            let key = (label.clone(), y_index);
            let index = match names.get(&key) {
                Some(index) => *index,
                None if series.len() >= MAX_SERIES => {
                    dropped_series.insert(key);
                    continue;
                }
                None => {
                    let column = &columns[*y].name;
                    series.push(Series {
                        name: match (group.is_empty(), ys.len()) {
                            (true, _) => column.clone(),
                            (false, 1) => label.clone(),
                            (false, _) => format!("{label}: {column}"),
                        },
                        points: Vec::new(),
                    });
                    names.insert(key, series.len() - 1);
                    series.len() - 1
                }
            };
            let ys_here = values(*y);
            for (i, position) in positions.iter().enumerate() {
                let Some(at) = position else { continue };
                if kept >= MAX_POINTS {
                    points_cut = true;
                    break;
                }
                kept += 1;
                let value = ys_here.get(i).copied().flatten();
                series[index].points.push((*at, value));
                // One flag column per y column marks that column; otherwise
                // every flag marks the first one.
                let flag = row_flags.iter().enumerate().find_map(|(f, flags)| {
                    let mine = if row_flags.len() == ys.len() {
                        f == y_index
                    } else {
                        y_index == 0
                    };
                    flags
                        .get(i)
                        .copied()
                        .flatten()
                        .filter(|v| mine && *v != 0.0)
                });
                if let (Some(flag), Some(y)) = (flag, value) {
                    anomalies.push(Anomaly {
                        series: index,
                        x: *at,
                        y,
                        up: flag > 0.0,
                    });
                }
            }
        }
    }
    if !series
        .iter()
        .any(|s| s.points.iter().any(|p| p.1.is_some()))
    {
        return Err(ChartProblem::NothingToPlot);
    }

    if categorical {
        if categories.iter().all(|c| matches!(c, Category::Time(_))) {
            sort_time_categories(&mut categories, &mut series, &mut anomalies);
        }
        let mut added_up = false;
        for s in &mut series {
            added_up |= merge_same_x(&mut s.points);
        }
        if added_up {
            notes.push(ChartNote::RowsAddedUp);
        }
    } else if spec.kind != RenderKind::Scatter {
        for s in &mut series {
            s.points.sort_by(|a, b| a.0.total_cmp(&b.0));
        }
    }
    if spec.accumulate {
        for s in &mut series {
            let mut total = 0.0;
            for (_, y) in &mut s.points {
                if let Some(y) = y {
                    total += *y;
                    *y = total;
                }
            }
        }
        for a in &mut anomalies {
            if let Some(y) = series[a.series]
                .points
                .iter()
                .find(|p| p.0 == a.x)
                .and_then(|p| p.1)
            {
                a.y = y;
            }
        }
    }
    if !dropped_series.is_empty() {
        notes.push(ChartNote::SeriesNotShown(dropped_series.len()));
    }
    if !dropped_categories.is_empty() {
        notes.push(ChartNote::CategoriesNotShown(dropped_categories.len()));
    }
    if points_cut {
        notes.push(ChartNote::PointsNotShown);
    }
    if spec.kind == RenderKind::Scatter {
        let left_out: usize = series
            .iter()
            .map(|s| s.points.iter().filter(|p| p.1.is_some()).count())
            .map(|dots| dots - dots.div_ceil(dot_step(dots)))
            .sum();
        if left_out > 0 {
            notes.push(ChartNote::DotsNotShown(left_out));
        }
    }
    if skipped > 0 {
        notes.push(ChartNote::RowsSkipped(skipped));
    }
    Ok(Points {
        axis: match (categorical, x_shape) {
            (true, _) => XAxis::Categories(categories),
            (false, Shape::Time) => XAxis::Time,
            (false, _) => XAxis::Number,
        },
        series,
        anomalies,
    })
}

fn sort_time_categories(
    categories: &mut [Category],
    series: &mut [Series],
    anomalies: &mut [Anomaly],
) {
    let time = |c: &Category| match c {
        Category::Time(at) => *at,
        Category::Text(_) => 0.0,
    };
    let mut order: Vec<usize> = (0..categories.len()).collect();
    order.sort_by(|a, b| time(&categories[*a]).total_cmp(&time(&categories[*b])));
    let mut moved_to = vec![0usize; order.len()];
    for (new, old) in order.iter().enumerate() {
        moved_to[*old] = new;
    }
    categories.sort_by(|a, b| time(a).total_cmp(&time(b)));
    for s in series {
        for p in &mut s.points {
            p.0 = moved_to[p.0 as usize] as f64;
        }
    }
    for a in anomalies {
        a.x = moved_to[a.x as usize] as f64;
    }
}

/// Sort by x and add up values at the same x. `true` when any were.
fn merge_same_x(points: &mut Vec<(f64, Option<f64>)>) -> bool {
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged = false;
    points.dedup_by(|next, kept| {
        if next.0 != kept.0 {
            return false;
        }
        merged = true;
        kept.1 = match (kept.1, next.1) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
        true
    });
    merged
}

/// The columns that look like the flag output of
/// `series_decompose_anomalies`: named after anomalies, holding only -1, 0
/// and 1.
pub fn anomaly_columns(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> Vec<usize> {
    let flag = |n: f64| n == 0.0 || n == 1.0 || n == -1.0;
    (0..columns.len())
        .filter(|i| {
            let name = columns[*i].name.to_ascii_lowercase();
            (name.contains("anomal") && !name.contains("score") && !name.contains("baseline"))
                || name.contains("ad_flag")
        })
        .filter(|i| match shape(&columns[*i]) {
            Shape::Number => rows
                .iter()
                .all(|row| cell_number(row.get(*i)).is_none_or(flag)),
            Shape::Array => {
                array_shape(rows, *i) == Some(Shape::Number)
                    && rows.iter().all(|row| {
                        cell_array(row.get(*i))
                            .unwrap_or_default()
                            .iter()
                            .all(|v| json_number(v).is_none_or(flag))
                    })
            }
            _ => false,
        })
        .collect()
}

fn slices(
    spec: &RenderSpec,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    notes: &mut Vec<ChartNote>,
) -> Result<Vec<Slice>, ChartProblem> {
    let labels = match (&spec.x_column, find_all(columns, &spec.series)?) {
        (_, named) if !named.is_empty() => named,
        (Some(name), _) => vec![find(columns, name)?],
        // A treemap nests every text column; a pie uses the first column.
        (None, _) if spec.kind == RenderKind::Treemap => (0..columns.len())
            .filter(|i| shape(&columns[*i]) != Shape::Number)
            .collect(),
        (None, _) => vec![0],
    };
    let value = match spec.y_columns.first() {
        Some(name) => find(columns, name)?,
        None => (0..columns.len())
            .find(|i| !labels.contains(i) && shape(&columns[*i]) == Shape::Number)
            .ok_or(ChartProblem::NoNumericColumn)?,
    };
    let mut order: Vec<String> = Vec::new();
    let mut totals: HashMap<String, f64> = HashMap::new();
    let (mut skipped, mut added_up) = (0usize, false);
    for row in rows {
        let label = labels
            .iter()
            .map(|i| cell_text(row.get(*i)))
            .collect::<Vec<_>>()
            .join(", ");
        match cell_number(row.get(value)).filter(|n| *n > 0.0) {
            None => skipped += 1,
            Some(n) => {
                if let Some(total) = totals.get_mut(&label) {
                    *total += n;
                    added_up = true;
                } else {
                    order.push(label.clone());
                    totals.insert(label, n);
                }
            }
        }
    }
    if order.is_empty() {
        return Err(ChartProblem::NothingToPlot);
    }
    let mut out: Vec<Slice> = order
        .into_iter()
        .map(|label| Slice {
            value: totals[&label],
            label,
        })
        .collect();
    out.sort_by(|a, b| b.value.total_cmp(&a.value));
    if out.len() > MAX_SLICES {
        notes.push(ChartNote::SlicesNotShown(out.len() - MAX_SLICES));
        out.truncate(MAX_SLICES);
    }
    if added_up {
        notes.push(ChartNote::RowsAddedUp);
    }
    if skipped > 0 {
        notes.push(ChartNote::RowsSkipped(skipped));
    }
    Ok(out)
}

fn ladder(
    spec: &RenderSpec,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    notes: &mut Vec<ChartNote>,
) -> Result<Timeline, ChartProblem> {
    let count = columns.len();
    if count < 2 {
        return Err(ChartProblem::NoStartAndEnd);
    }
    let (start, end) = (count - 2, count - 1);
    let is_time = match (shape(&columns[start]), shape(&columns[end])) {
        (Shape::Time, Shape::Time) => true,
        (Shape::Number, Shape::Number) => false,
        _ => return Err(ChartProblem::NoStartAndEnd),
    };
    let labels = match find_all(columns, &spec.series)? {
        named if !named.is_empty() => named,
        _ => (0..start).collect(),
    };
    let at = |row: &[CellValue], column: usize| {
        if is_time {
            cell_time(row.get(column))
        } else {
            cell_number(row.get(column))
        }
    };
    let mut lanes: Vec<Lane> = Vec::new();
    let mut lane_at: HashMap<String, usize> = HashMap::new();
    let mut skipped = 0;
    for (index, row) in rows.iter().enumerate() {
        let (Some(a), Some(b)) = (at(row, start), at(row, end)) else {
            skipped += 1;
            continue;
        };
        let label = labels
            .iter()
            .map(|i| cell_text(row.get(*i)))
            .collect::<Vec<_>>()
            .join(", ");
        let lane = *lane_at.entry(label.clone()).or_insert_with(|| {
            lanes.push(Lane {
                label,
                depth: 0,
                has_children: false,
                spans: Vec::new(),
            });
            lanes.len() - 1
        });
        lanes[lane].spans.push(Span {
            start: a.min(b),
            end: a.max(b),
            row: index,
        });
    }
    if skipped > 0 {
        notes.push(ChartNote::RowsSkipped(skipped));
    }
    finish_timeline(lanes, is_time, notes)
}

fn finish_timeline(
    mut lanes: Vec<Lane>,
    is_time: bool,
    notes: &mut Vec<ChartNote>,
) -> Result<Timeline, ChartProblem> {
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for span in lanes.iter().flat_map(|l| &l.spans) {
        min = min.min(span.start);
        max = max.max(span.end);
    }
    if !min.is_finite() {
        return Err(ChartProblem::NothingToPlot);
    }
    if lanes.len() > MAX_LANES {
        notes.push(ChartNote::LanesNotShown(lanes.len() - MAX_LANES));
        lanes.truncate(MAX_LANES);
    }
    Ok(Timeline {
        lanes,
        min,
        max,
        is_time,
    })
}

/// Events on a time line, one lane per value of the first of `slices`, with
/// a lane below it per value of the next, and so on. The first datetime
/// column is the start, the second (when there is one) the end. A result in
/// the OpenTelemetry shape with no slices is laid out as its span tree.
pub fn time_pivot(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    slices: &[usize],
) -> Result<(Timeline, Vec<ChartNote>), ChartProblem> {
    if rows.is_empty() {
        return Err(ChartProblem::NoRows);
    }
    let mut times = (0..columns.len()).filter(|i| shape(&columns[*i]) == Shape::Time);
    let start = times.next().ok_or(ChartProblem::NoTimeColumn)?;
    let end = times.next();
    let spans: Vec<Span> = rows
        .iter()
        .enumerate()
        .filter_map(|(row, cells)| {
            let a = cell_time(cells.get(start))?;
            let b = end.and_then(|e| cell_time(cells.get(e))).unwrap_or(a);
            Some(Span {
                start: a.min(b),
                end: a.max(b),
                row,
            })
        })
        .collect();
    let mut notes = Vec::new();
    if spans.len() < rows.len() {
        notes.push(ChartNote::RowsSkipped(rows.len() - spans.len()));
    }
    let mut lanes = Vec::new();
    slice_lanes(rows, slices, 0, spans, &mut lanes);
    let timeline = finish_timeline(lanes, true, &mut notes)?;
    Ok((timeline, notes))
}

fn slice_lanes(
    rows: &[Vec<CellValue>],
    slices: &[usize],
    depth: usize,
    spans: Vec<Span>,
    out: &mut Vec<Lane>,
) {
    let Some((column, below)) = slices.split_first() else {
        if depth == 0 {
            out.push(Lane {
                label: String::new(),
                depth,
                has_children: false,
                spans,
            });
        }
        return;
    };
    let mut groups: BTreeMap<String, Vec<Span>> = BTreeMap::new();
    for span in spans {
        groups
            .entry(cell_text(rows[span.row].get(*column)))
            .or_default()
            .push(span);
    }
    for (label, spans) in groups {
        out.push(Lane {
            label,
            depth,
            has_children: !below.is_empty(),
            spans: spans.clone(),
        });
        slice_lanes(rows, below, depth + 1, spans, out);
    }
}

/// The span tree of a result with OpenTelemetry's `SpanID`, `ParentID` and
/// `SpanName` columns, parents above their children; `None` for any other
/// result.
pub fn span_tree(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
) -> Option<(Timeline, Vec<ChartNote>)> {
    let (id, parent, name) = (
        find(columns, "SpanID").ok()?,
        find(columns, "ParentID").ok()?,
        find(columns, "SpanName").ok()?,
    );
    let (flat, mut notes) = time_pivot(columns, rows, &[]).ok()?;
    let spans: HashMap<usize, Span> = flat
        .lanes
        .first()?
        .spans
        .iter()
        .map(|s| (s.row, *s))
        .collect();
    let ids: std::collections::HashSet<String> = spans
        .keys()
        .map(|row| cell_text(rows[*row].get(id)))
        .collect();
    let mut order: Vec<usize> = spans.keys().copied().collect();
    order.sort_by(|a, b| {
        spans[a]
            .start
            .total_cmp(&spans[b].start)
            .then_with(|| a.cmp(b))
    });
    let mut children: HashMap<String, Vec<usize>> = HashMap::new();
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for row in &order {
        let above = cell_text(rows[*row].get(parent));
        if ids.contains(&above) && above != cell_text(rows[*row].get(id)) {
            children.entry(above).or_default().push(*row);
        } else {
            stack.push((*row, 0));
        }
    }
    stack.reverse();
    let mut lanes = Vec::new();
    while let Some((row, depth)) = stack.pop() {
        // Taken out, so repeated ids and loops cannot visit a span twice.
        let below = children
            .remove(&cell_text(rows[row].get(id)))
            .unwrap_or_default();
        lanes.push(Lane {
            label: cell_text(rows[row].get(name)),
            depth,
            has_children: !below.is_empty(),
            spans: vec![spans[&row]],
        });
        stack.extend(below.into_iter().rev().map(|child| (child, depth + 1)));
    }
    // Spans in a loop have no root: list them rather than lose them.
    let mut looped: Vec<usize> = children.into_values().flatten().collect();
    looped.sort_unstable();
    lanes.extend(looped.into_iter().map(|row| Lane {
        label: cell_text(rows[row].get(name)),
        depth: 0,
        has_children: false,
        spans: vec![spans[&row]],
    }));
    let timeline = finish_timeline(lanes, true, &mut notes).ok()?;
    Some((timeline, notes))
}

/// For each series, `(x, bottom, top)`, stacked in series order. Values
/// below zero stack downwards. With `percent`, every x adds up to 100.
pub fn stack(series: &[&Series], percent: bool) -> Vec<Vec<(f64, f64, f64)>> {
    let mut xs: Vec<f64> = series
        .iter()
        .flat_map(|s| s.points.iter().map(|p| p.0))
        .collect();
    xs.sort_by(f64::total_cmp);
    xs.dedup();
    let index = |x: f64| xs.binary_search_by(|probe| probe.total_cmp(&x)).ok();
    let values: Vec<Vec<f64>> = series
        .iter()
        .map(|s| {
            let mut at = vec![0.0; xs.len()];
            for (x, y) in &s.points {
                if let (Some(i), Some(y)) = (index(*x), y) {
                    at[i] += *y;
                }
            }
            at
        })
        .collect();
    let scale: Vec<f64> = (0..xs.len())
        .map(|i| {
            let total: f64 = values.iter().map(|v| v[i].abs()).sum();
            if percent && total > 0.0 {
                100.0 / total
            } else {
                1.0
            }
        })
        .collect();
    let (mut above, mut below) = (vec![0.0; xs.len()], vec![0.0; xs.len()]);
    values
        .iter()
        .map(|v| {
            (0..xs.len())
                .map(|i| {
                    let height = v[i] * scale[i];
                    let edge = if height < 0.0 {
                        &mut below[i]
                    } else {
                        &mut above[i]
                    };
                    let bottom = *edge;
                    *edge += height;
                    (xs[i], bottom, *edge)
                })
                .collect()
        })
        .collect()
}

/// Round values from `min` to `max`, about `target` of them.
pub fn number_ticks(min: f64, max: f64, target: usize) -> Vec<f64> {
    let span = max - min;
    if !span.is_finite() || span <= 0.0 || target == 0 {
        return vec![min];
    }
    let rough = span / target as f64;
    let power = 10f64.powf(rough.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0]
        .iter()
        .map(|m| m * power)
        .find(|s| *s >= rough * 0.999)
        .unwrap_or(10.0 * power);
    let first = (min / step).ceil();
    let last = (max / step + 1e-9).floor();
    (0..=(last - first).max(0.0) as usize)
        .take(200)
        .map(|i| (first + i as f64) * step)
        // Not "-0".
        .map(|v| if v == 0.0 { 0.0 } else { v })
        .collect()
}

const SECOND: f64 = 1_000.0;
const MINUTE: f64 = 60.0 * SECOND;
const HOUR: f64 = 60.0 * MINUTE;
const DAY: f64 = 24.0 * HOUR;

/// Times to label between `min` and `max`, at most about `target`, and the
/// `strftime` pattern that tells them apart. `offset_ms` is the display time
/// zone's offset from UTC, so that day ticks fall on local midnight.
pub fn time_ticks(min: f64, max: f64, target: usize, offset_ms: f64) -> (Vec<f64>, &'static str) {
    const STEPS: &[f64] = &[
        1.0,
        5.0,
        10.0,
        50.0,
        100.0,
        500.0,
        SECOND,
        5.0 * SECOND,
        15.0 * SECOND,
        30.0 * SECOND,
        MINUTE,
        5.0 * MINUTE,
        15.0 * MINUTE,
        30.0 * MINUTE,
        HOUR,
        3.0 * HOUR,
        6.0 * HOUR,
        12.0 * HOUR,
        DAY,
        2.0 * DAY,
        7.0 * DAY,
        14.0 * DAY,
    ];
    let span = (max - min).max(0.0);
    if span == 0.0 {
        return (vec![min], "%Y-%m-%d %H:%M:%S");
    }
    let rough = span / target.max(1) as f64;
    let Some(step) = STEPS.iter().copied().find(|s| *s >= rough) else {
        return month_ticks(min, max, rough, offset_ms);
    };
    let pattern = if step < SECOND {
        "%H:%M:%S%.3f"
    } else if step < MINUTE {
        "%H:%M:%S"
    } else if step < DAY {
        "%m-%d %H:%M"
    } else {
        "%Y-%m-%d"
    };
    let first = ((min + offset_ms) / step).ceil() * step - offset_ms;
    let ticks = (0..200)
        .map(|i| first + i as f64 * step)
        .take_while(|t| *t <= max)
        .collect();
    (ticks, pattern)
}

fn month_ticks(min: f64, max: f64, rough: f64, offset_ms: f64) -> (Vec<f64>, &'static str) {
    let months = (rough / (30.0 * DAY)).ceil().max(1.0) as i32;
    let months = [1, 3, 6, 12, 24, 60, 120, 600, 1_200]
        .into_iter()
        .find(|m| *m >= months)
        .unwrap_or(12_000);
    let Some(from) = DateTime::<Utc>::from_timestamp_millis((min + offset_ms) as i64) else {
        return (vec![min], "%Y-%m-%d");
    };
    let mut month = from.year() * 12 + from.month0() as i32;
    month -= month.rem_euclid(months);
    let mut ticks = Vec::new();
    while ticks.len() < 200 {
        let Some(at) =
            NaiveDate::from_ymd_opt(month.div_euclid(12), month.rem_euclid(12) as u32 + 1, 1)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
        else {
            break;
        };
        let at = at.and_utc().timestamp_millis() as f64 - offset_ms;
        if at > max {
            break;
        }
        if at >= min {
            ticks.push(at);
        }
        month += months;
    }
    (ticks, if months >= 12 { "%Y" } else { "%Y-%m" })
}

/// A rectangle in the unit square.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UnitRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Rectangles with areas in proportion to `slices`, in the same order.
/// `aspect` is the width of the drawing divided by its height.
pub fn treemap(slices: &[Slice], aspect: f64) -> Vec<UnitRect> {
    fn split(values: &[f64], area: UnitRect, aspect: f64, out: &mut Vec<UnitRect>) {
        match values {
            [] => {}
            [_] => out.push(area),
            _ => {
                let total: f64 = values.iter().sum();
                let mut left = values[0];
                let mut at = 1;
                while at < values.len() - 1 && left + values[at] / 2.0 < total / 2.0 {
                    left += values[at];
                    at += 1;
                }
                let share = if total > 0.0 { left / total } else { 0.5 };
                let (mut a, mut b) = (area, area);
                if area.w * aspect >= area.h {
                    a.w = area.w * share;
                    b.x = area.x + a.w;
                    b.w = area.w - a.w;
                } else {
                    a.h = area.h * share;
                    b.y = area.y + a.h;
                    b.h = area.h - a.h;
                }
                split(&values[..at], a, aspect, out);
                split(&values[at..], b, aspect, out);
            }
        }
    }
    let values: Vec<f64> = slices.iter().map(|s| s.value).collect();
    let mut out = Vec::with_capacity(values.len());
    let unit = UnitRect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    split(&values, unit, aspect.max(0.01), &mut out);
    out
}

/// The part of an axis on screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scale {
    pub min: f64,
    pub max: f64,
    pub log: bool,
}

impl Scale {
    /// `values` with a little room; a log scale only when all are above zero.
    fn over(min: f64, max: f64, log: bool) -> Self {
        let log = log && min > 0.0;
        if min < max {
            return Self { min, max, log };
        }
        let room = if min == 0.0 { 1.0 } else { min.abs() * 0.1 };
        Self {
            min: if log { min / 2.0 } else { min - room },
            max: if log { max * 2.0 } else { max + room },
            log,
        }
    }

    /// Where `value` lies: 0 at `min`, 1 at `max`.
    pub fn at(&self, value: f64) -> f64 {
        if self.log {
            let floor = value.max(f64::MIN_POSITIVE);
            (floor.ln() - self.min.ln()) / (self.max.ln() - self.min.ln())
        } else {
            (value - self.min) / (self.max - self.min)
        }
    }

    /// The value at a fraction: the inverse of [`Self::at`].
    pub fn value(&self, at: f64) -> f64 {
        if self.log {
            (self.min.ln() + at * (self.max.ln() - self.min.ln())).exp()
        } else {
            self.min + at * (self.max - self.min)
        }
    }

    pub fn ticks(&self, target: usize) -> Vec<f64> {
        if !self.log {
            return number_ticks(self.min, self.max, target);
        }
        let from = (self.min.log10() - 1e-9).ceil() as i32;
        let to = (self.max.log10() + 1e-9).floor() as i32;
        let step = ((to - from) / target.max(1) as i32 + 1).max(1) as usize;
        let powers: Vec<f64> = (from..=to).step_by(step).map(|p| 10f64.powi(p)).collect();
        if powers.len() < 2 {
            number_ticks(self.min, self.max, target)
        } else {
            powers
        }
    }
}

/// A shape in a panel's unit square: x to the right, y down from the top.
#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    /// Split at gaps, so every point is joined to the next.
    Line {
        series: usize,
        points: Vec<(f32, f32)>,
    },
    /// `(x, top, bottom)`.
    Area {
        series: usize,
        points: Vec<(f32, f32, f32)>,
    },
    Bar {
        series: usize,
        area: UnitRect,
    },
    Dot {
        series: usize,
        x: f32,
        y: f32,
    },
    Anomaly {
        x: f32,
        y: f32,
        up: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Panel {
    /// Indexes into [`Points::series`].
    pub series: Vec<usize>,
    /// Runs left to right, or top to bottom when `horizontal`.
    pub x: Scale,
    /// Runs bottom to top, or left to right when `horizontal`.
    pub y: Scale,
    /// Bars lie on their side.
    pub horizontal: bool,
    /// Each series has its own y scale, so `y` has no single reading.
    pub own_scales: bool,
    pub marks: Vec<Mark>,
}

/// Points joined by one line at most; beyond that each step keeps its
/// extremes, so no spike is lost.
const LINE_POINTS: usize = 4_000;
/// Dots of one series drawn at most.
const SERIES_DOTS: usize = 20_000;

/// One dot in this many is drawn for a series with `dots` of them.
fn dot_step(dots: usize) -> usize {
    dots.div_ceil(SERIES_DOTS).max(1)
}

/// `points` with the first, the last and the extremes of every edge kept in
/// each step. A line has one edge, an area a lower and an upper one.
fn thin<T: Copy, const EDGES: usize>(points: Vec<T>, edges: impl Fn(&T) -> [f64; EDGES]) -> Vec<T> {
    if points.len() <= LINE_POINTS {
        return points;
    }
    let step = points.len().div_ceil(LINE_POINTS / (2 + 2 * EDGES));
    points
        .chunks(step)
        .flat_map(|chunk| {
            let mut keep = vec![0, chunk.len() - 1];
            for edge in 0..EDGES {
                let (mut low, mut high) = (0, 0);
                for (i, p) in chunk.iter().enumerate() {
                    if edges(p)[edge] < edges(&chunk[low])[edge] {
                        low = i;
                    }
                    if edges(p)[edge] > edges(&chunk[high])[edge] {
                        high = i;
                    }
                }
                keep.extend([low, high]);
            }
            keep.sort_unstable();
            keep.dedup();
            keep.into_iter().map(|i| chunk[i]).collect::<Vec<_>>()
        })
        .collect()
}

/// The panels to paint for `points`, leaving out the series in `hidden`.
/// Empty when every series is hidden.
pub fn plot(spec: &RenderSpec, points: &Points, hidden: &[usize]) -> Vec<Panel> {
    let shown: Vec<usize> = (0..points.series.len())
        .filter(|i| !hidden.contains(i))
        .filter(|i| points.series[*i].points.iter().any(|p| p.1.is_some()))
        .collect();
    if shown.is_empty() {
        return Vec::new();
    }
    if spec.split == YSplit::Panels {
        return shown
            .into_iter()
            .take(MAX_PANELS)
            .map(|i| panel(spec, points, vec![i]))
            .collect();
    }
    vec![panel(spec, points, shown)]
}

fn panel(spec: &RenderSpec, points: &Points, shown: Vec<usize>) -> Panel {
    let bars = matches!(spec.kind, RenderKind::Bar | RenderKind::Column);
    let filled = bars || spec.kind == RenderKind::Area;
    let stacked = filled && spec.stacking != Stacking::None;
    let own_scales = spec.split == YSplit::Axes && shown.len() > 1 && !stacked;
    let series: Vec<&Series> = shown.iter().map(|i| &points.series[*i]).collect();
    let stacks = if stacked {
        stack(&series, spec.stacking == Stacking::Stacked100)
    } else {
        Vec::new()
    };

    let span = |values: &mut dyn Iterator<Item = f64>| {
        values.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        })
    };
    let x = match &points.axis {
        XAxis::Categories(categories) => Scale {
            min: -0.5,
            max: categories.len() as f64 - 0.5,
            log: false,
        },
        axis => {
            let (lo, hi) = span(
                &mut series
                    .iter()
                    .flat_map(|s| s.points.iter().filter(|p| p.1.is_some()).map(|p| p.0)),
            );
            Scale::over(lo, hi, spec.x_log && *axis == XAxis::Number)
        }
    };
    let y_over = |values: &mut dyn Iterator<Item = f64>| {
        let (mut lo, mut hi) = span(values);
        // Bars and areas are read from zero, except on a log scale.
        if filled && !(spec.y_log && lo > 0.0) {
            lo = lo.min(0.0);
            hi = hi.max(0.0);
        }
        lo = spec.y_min.unwrap_or(lo);
        hi = spec.y_max.unwrap_or(hi).max(lo);
        Scale::over(lo, hi, spec.y_log)
    };
    let y = if stacked {
        y_over(&mut stacks.iter().flatten().flat_map(|p| [p.1, p.2]))
    } else {
        y_over(
            &mut series
                .iter()
                .flat_map(|s| s.points.iter().filter_map(|p| p.1)),
        )
    };
    let horizontal = spec.kind == RenderKind::Bar;
    let mut out = Panel {
        x,
        y,
        horizontal,
        own_scales,
        marks: Vec::new(),
        series: shown,
    };
    let clamp = |v: f64| v.clamp(0.0, 1.0);
    let bar_width = {
        let slots = match &points.axis {
            XAxis::Categories(categories) => categories.len(),
            _ => series.iter().map(|s| s.points.len()).max().unwrap_or(1),
        };
        0.8 / slots.max(1) as f64
    };
    for (place, index) in out.series.iter().enumerate() {
        let index = *index;
        let one = series[place];
        let y = if own_scales {
            y_over(&mut one.points.iter().filter_map(|p| p.1))
        } else {
            out.y
        };
        // (x, from, to): from zero, or from the top of the series below.
        let spans: Vec<(f64, f64, f64)> = if stacked {
            stacks[place].clone()
        } else {
            let base = if y.log { y.min } else { 0.0 };
            one.points
                .iter()
                .filter_map(|(x, v)| Some((*x, base, (*v)?)))
                .collect()
        };
        if bars {
            let (width, shift) = if stacked {
                (bar_width, 0.0)
            } else {
                let width = bar_width / out.series.len() as f64;
                (width, width * place as f64)
            };
            for (at, from, to) in spans {
                let start = out.x.at(at) - bar_width / 2.0 + shift;
                let (a, b) = (clamp(y.at(from)), clamp(y.at(to)));
                let (low, high) = (a.min(b), a.max(b));
                let area = if horizontal {
                    UnitRect {
                        x: low,
                        y: start,
                        w: high - low,
                        h: width,
                    }
                } else {
                    UnitRect {
                        x: start,
                        y: 1.0 - high,
                        w: width,
                        h: high - low,
                    }
                };
                out.marks.push(Mark::Bar {
                    series: index,
                    area,
                });
            }
            continue;
        }
        if spec.kind == RenderKind::Area {
            // A stack counts a missing value as zero; a single area breaks there,
            // as a line does.
            let runs: Vec<Vec<(f64, f64, f64)>> = if stacked {
                vec![spans]
            } else {
                let base = if y.log { y.min } else { 0.0 };
                one.points
                    .split(|p| p.1.is_none())
                    .map(|run| {
                        run.iter()
                            .filter_map(|(x, v)| Some((*x, base, (*v)?)))
                            .collect()
                    })
                    .collect()
            };
            for run in runs {
                let edge = |v: f64| (1.0 - clamp(y.at(v))) as f32;
                match run.as_slice() {
                    [] => {}
                    [(at, _, to)] => out.marks.push(Mark::Dot {
                        series: index,
                        x: out.x.at(*at) as f32,
                        y: edge(*to),
                    }),
                    _ => {
                        let points = thin(run, |(_, from, to)| [*from, *to])
                            .into_iter()
                            .map(|(at, from, to)| (out.x.at(at) as f32, edge(to), edge(from)))
                            .collect();
                        out.marks.push(Mark::Area {
                            series: index,
                            points,
                        });
                    }
                }
            }
            continue;
        }
        let place = |x: f64, v: f64| (out.x.at(x) as f32, (1.0 - clamp(y.at(v))) as f32);
        if spec.kind == RenderKind::Scatter {
            let dots = one.points.iter().filter(|p| p.1.is_some()).count();
            out.marks.extend(
                one.points
                    .iter()
                    .filter_map(|(x, v)| Some(place(*x, (*v)?)))
                    .step_by(dot_step(dots))
                    .map(|(x, y)| Mark::Dot {
                        series: index,
                        x,
                        y,
                    }),
            );
            continue;
        }
        let mut run: Vec<(f64, f64)> = Vec::new();
        let mut runs = Vec::new();
        for (x, v) in &one.points {
            match v {
                Some(v) => run.push((*x, *v)),
                None => runs.push(std::mem::take(&mut run)),
            }
        }
        runs.push(run);
        for run in runs {
            match run.as_slice() {
                [] => {}
                // A lone point has no line to show it.
                [(x, v)] => {
                    let (x, y) = place(*x, *v);
                    out.marks.push(Mark::Dot {
                        series: index,
                        x,
                        y,
                    });
                }
                _ => out.marks.push(Mark::Line {
                    series: index,
                    points: thin(run, |p| [p.1])
                        .into_iter()
                        .map(|(x, v)| place(x, v))
                        .collect(),
                }),
            }
        }
        for a in points.anomalies.iter().filter(|a| a.series == index) {
            let (x, y) = place(a.x, a.y);
            out.marks.push(Mark::Anomaly { x, y, up: a.up });
        }
    }
    out
}

/// The x nearest to `at` that any of `shown` has a value for, and the value
/// of each series there.
pub fn values_near(points: &Points, shown: &[usize], at: f64) -> Option<(f64, Vec<(usize, f64)>)> {
    let nearest = |series: &Series| {
        series
            .points
            .iter()
            .filter_map(|p| Some((p.0, p.1?)))
            .min_by(|a, b| (a.0 - at).abs().total_cmp(&(b.0 - at).abs()))
    };
    let found: Vec<(usize, (f64, f64))> = shown
        .iter()
        .filter_map(|i| Some((*i, nearest(points.series.get(*i)?)?)))
        .collect();
    let x = found
        .iter()
        .map(|(_, p)| p.0)
        .min_by(|a, b| (a - at).abs().total_cmp(&(b - at).abs()))?;
    Some((
        x,
        found
            .into_iter()
            .filter(|(_, p)| p.0 == x)
            .map(|(i, p)| (i, p.1))
            .collect(),
    ))
}

/// One row per value of column `by`, most rows first: the row count, then
/// sum, average, minimum and maximum of every numeric column, over the
/// values that are not null. Columns are named as `summarize` names them.
pub fn group_by(columns: &[ResultColumn], rows: &[Vec<CellValue>], by: usize) -> RawTable {
    #[derive(Clone, Default)]
    struct Totals {
        count: usize,
        sum: f64,
        whole: Option<i128>,
        min: Option<(f64, CellValue)>,
        max: Option<(f64, CellValue)>,
    }
    let measures: Vec<usize> = (0..columns.len())
        .filter(|i| *i != by && shape(&columns[*i]) == Shape::Number)
        .collect();
    let mut order: Vec<(CellValue, usize, Vec<Totals>)> = Vec::new();
    let mut at: HashMap<Option<String>, usize> = HashMap::new();
    for row in rows {
        let value = row.get(by).cloned().unwrap_or(CellValue::Null);
        let key = (!matches!(value, CellValue::Null)).then(|| cell_text(Some(&value)));
        let index = *at.entry(key).or_insert_with(|| {
            let empty = Totals {
                whole: Some(0),
                ..Totals::default()
            };
            order.push((value, 0, vec![empty; measures.len()]));
            order.len() - 1
        });
        let (_, count, totals) = &mut order[index];
        *count += 1;
        for (total, column) in totals.iter_mut().zip(&measures) {
            let (Some(n), Some(cell)) = (cell_number(row.get(*column)), row.get(*column)) else {
                continue;
            };
            total.count += 1;
            total.sum += n;
            total.whole = match (total.whole, cell) {
                (Some(sum), CellValue::I64(n)) => Some(sum + i128::from(*n)),
                _ => None,
            };
            if total.min.as_ref().is_none_or(|(m, _)| n < *m) {
                total.min = Some((n, cell.clone()));
            }
            if total.max.as_ref().is_none_or(|(m, _)| n > *m) {
                total.max = Some((n, cell.clone()));
            }
        }
    }
    order.sort_by_key(|(_, count, _)| std::cmp::Reverse(*count));
    let column = |name: String, data_type: &str| ResultColumn {
        name,
        data_type: data_type.to_string(),
        nullable: true,
    };
    let mut out = RawTable {
        columns: vec![
            columns
                .get(by)
                .cloned()
                .unwrap_or_else(|| column(String::new(), "string")),
            column("count_".to_string(), "long"),
        ],
        ..RawTable::default()
    };
    for measure in &measures {
        let ResultColumn {
            name, data_type, ..
        } = &columns[*measure];
        let whole = matches!(data_type.as_str(), "int" | "long");
        for (prefix, data_type) in [
            ("sum", if whole { "long" } else { "real" }),
            ("avg", "real"),
            ("min", data_type.as_str()),
            ("max", data_type.as_str()),
        ] {
            out.columns
                .push(column(format!("{prefix}_{name}"), data_type));
        }
    }
    let real = |n: Option<f64>| n.map_or(CellValue::Null, CellValue::F64);
    out.rows = order
        .into_iter()
        .map(|(value, count, totals)| {
            let mut row = vec![value, CellValue::I64(count as i64)];
            for t in totals {
                let some = t.count > 0;
                row.push(match t.whole.and_then(|w| i64::try_from(w).ok()) {
                    Some(whole) if some => CellValue::I64(whole),
                    _ => real(some.then_some(t.sum)),
                });
                row.push(real(some.then(|| t.sum / t.count as f64)));
                row.push(t.min.map_or(CellValue::Null, |(_, cell)| cell));
                row.push(t.max.map_or(CellValue::Null, |(_, cell)| cell));
            }
            row
        })
        .collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(spec: &[(&str, &str)]) -> Vec<ResultColumn> {
        spec.iter()
            .map(|(name, data_type)| ResultColumn {
                name: (*name).to_string(),
                data_type: (*data_type).to_string(),
                nullable: true,
            })
            .collect()
    }

    fn s(text: &str) -> CellValue {
        CellValue::String(text.to_string())
    }

    fn wanted(json: &str) -> ResultVisualization {
        let raw: serde_json::Value = serde_json::from_str(json).unwrap();
        let text = |k: &str| raw[k].as_str().map(str::to_string);
        ResultVisualization {
            kind: text("Visualization").unwrap(),
            title: text("Title"),
            x_column: text("XColumn"),
            y_columns: Vec::new(),
            series: Vec::new(),
            mode: text("Kind"),
            raw_json: json.to_string(),
        }
    }

    fn chart_points(chart: &KustoChart) -> &Points {
        match &chart.body {
            ChartBody::Points(points) => points,
            other => panic!("not points: {other:?}"),
        }
    }

    #[test]
    fn reads_the_properties_the_service_sends() {
        let spec = RenderSpec::from_visualization(&wanted(
            r#"{"Visualization":"areachart","Title":"T","XColumn":null,"XTitle":"when","YAxis":"log","Legend":"hidden","YSplit":"panels","Accumulate":true,"Kind":"stacked100","Ymin":"NaN","Ymax":12.5,"AnomalyColumns":"a, b"}"#,
        ))
        .unwrap();
        assert_eq!(spec.kind, RenderKind::Area);
        assert_eq!(spec.stacking, Stacking::Stacked100);
        assert_eq!(spec.split, YSplit::Panels);
        assert_eq!(spec.x_title.as_deref(), Some("when"));
        assert_eq!((spec.y_min, spec.y_max), (None, Some(12.5)));
        assert_eq!(spec.anomaly_columns, ["a", "b"]);
        assert!(spec.y_log && spec.hide_legend && spec.accumulate && !spec.x_log);
        assert_eq!(
            RenderSpec::from_visualization(&wanted(r#"{"Visualization":"table"}"#)),
            None
        );
    }

    #[test]
    fn a_text_column_splits_a_timechart_into_series_in_time_order() {
        let columns = cols(&[("State", "string"), ("T", "datetime"), ("n", "long")]);
        let rows = vec![
            vec![s("TX"), s("2007-01-02T00:00:00Z"), CellValue::I64(2)],
            vec![s("KS"), s("2007-01-01T00:00:00Z"), CellValue::I64(5)],
            vec![s("TX"), s("2007-01-01T00:00:00Z"), CellValue::I64(1)],
            vec![s("TX"), CellValue::Null, CellValue::I64(9)],
        ];
        let chart = build(&RenderSpec::new(RenderKind::Time), &columns, &rows).unwrap();
        let points = chart_points(&chart);
        assert_eq!(points.axis, XAxis::Time);
        let names: Vec<_> = points.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["TX", "KS"]);
        let ys: Vec<_> = points.series[0].points.iter().map(|p| p.1).collect();
        assert_eq!(ys, [Some(1.0), Some(2.0)]);
        assert_eq!(chart.notes, [ChartNote::RowsSkipped(1)]);
    }

    #[test]
    fn make_series_arrays_expand_and_flags_mark_the_first_measure() {
        let columns = cols(&[
            ("num", "dynamic"),
            ("TimeStamp", "dynamic"),
            ("anomalies", "dynamic"),
            ("score", "dynamic"),
        ]);
        let rows = vec![vec![
            s("[1.0,9.0,null,-4.0]"),
            s(
                r#"["2017-01-05T00:00:00Z","2017-01-05T02:00:00Z","2017-01-05T04:00:00Z","2017-01-05T06:00:00Z"]"#,
            ),
            s("[0,1,0,-1]"),
            s("[0.1,3.5,0,-2.0]"),
        ]];
        let chart = build(&RenderSpec::new(RenderKind::Anomaly), &columns, &rows).unwrap();
        let points = chart_points(&chart);
        let names: Vec<_> = points.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["num", "score"]);
        assert_eq!(points.series[0].points[2].1, None);
        let marks: Vec<_> = points
            .anomalies
            .iter()
            .map(|a| (a.series, a.y, a.up))
            .collect();
        assert_eq!(marks, [(0, 9.0, true), (0, -4.0, false)]);
    }

    #[test]
    fn problems_name_what_is_missing() {
        let columns = cols(&[("State", "string"), ("n", "long")]);
        let rows = vec![vec![s("TX"), CellValue::I64(1)]];
        let mut spec = RenderSpec::new(RenderKind::Time);
        assert_eq!(
            build(&spec, &columns, &rows),
            Err(ChartProblem::NoTimeColumn)
        );
        spec.x_column = Some("Gone".into());
        assert_eq!(
            build(&spec, &columns, &rows),
            Err(ChartProblem::MissingColumn("Gone".into()))
        );
        assert_eq!(build(&spec, &columns, &[]), Err(ChartProblem::NoRows));
        assert_eq!(
            build(&RenderSpec::new(RenderKind::Column), &columns[..1], &rows),
            Err(ChartProblem::NoNumericColumn)
        );
    }

    #[test]
    fn a_column_chart_keeps_source_order_and_says_when_it_adds_up() {
        let columns = cols(&[("State", "string"), ("n", "long")]);
        let rows = vec![
            vec![s("TX"), CellValue::I64(1)],
            vec![s("KS"), CellValue::I64(5)],
            vec![s("TX"), CellValue::I64(2)],
        ];
        let chart = build(&RenderSpec::new(RenderKind::Column), &columns, &rows).unwrap();
        let points = chart_points(&chart);
        assert_eq!(
            points.axis,
            XAxis::Categories(vec![
                Category::Text("TX".into()),
                Category::Text("KS".into())
            ])
        );
        assert_eq!(
            points.series[0].points,
            [(0.0, Some(3.0)), (1.0, Some(5.0))]
        );
        assert_eq!(chart.notes, [ChartNote::RowsAddedUp]);
    }

    #[test]
    fn extra_series_are_counted_not_lost_silently() {
        let columns = cols(&[("T", "datetime"), ("Id", "string"), ("n", "long")]);
        let rows: Vec<_> = (0..MAX_SERIES + 7)
            .map(|i| {
                vec![
                    s("2024-01-01T00:00:00Z"),
                    s(&format!("id{i}")),
                    CellValue::I64(1),
                ]
            })
            .collect();
        let chart = build(&RenderSpec::new(RenderKind::Time), &columns, &rows).unwrap();
        assert_eq!(chart_points(&chart).series.len(), MAX_SERIES);
        assert_eq!(chart.notes, [ChartNote::SeriesNotShown(7)]);
    }

    #[test]
    fn ladder_reads_its_last_two_columns() {
        let columns = cols(&[
            ("State", "string"),
            ("min_StartTime", "datetime"),
            ("max_EndTime", "datetime"),
        ]);
        let rows = vec![
            vec![
                s("TX"),
                s("2007-01-01T00:00:00Z"),
                s("2007-01-03T00:00:00Z"),
            ],
            vec![s("KS"), s("2007-01-02T00:00:00Z"), CellValue::Null],
        ];
        let chart = build(&RenderSpec::new(RenderKind::Ladder), &columns, &rows).unwrap();
        let ChartBody::Timeline(t) = &chart.body else {
            panic!("not a timeline")
        };
        assert_eq!(t.lanes.len(), 1);
        assert_eq!(t.max - t.min, 2.0 * DAY);
        assert_eq!(chart.notes, [ChartNote::RowsSkipped(1)]);
    }

    #[test]
    fn time_pivot_nests_slices_and_keeps_row_numbers() {
        let columns = cols(&[("T", "datetime"), ("State", "string"), ("Kind", "string")]);
        let rows = vec![
            vec![s("2024-01-01T00:00:00Z"), s("TX"), s("Hail")],
            vec![s("2024-01-02T00:00:00Z"), s("KS"), s("Hail")],
            vec![s("2024-01-03T00:00:00Z"), s("TX"), s("Flood")],
        ];
        let (t, _) = time_pivot(&columns, &rows, &[1, 2]).unwrap();
        let lanes: Vec<_> = t
            .lanes
            .iter()
            .map(|l| (l.depth, l.label.as_str(), l.spans.len()))
            .collect();
        assert_eq!(
            lanes,
            [
                (0, "KS", 1),
                (1, "Hail", 1),
                (0, "TX", 2),
                (1, "Flood", 1),
                (1, "Hail", 1)
            ]
        );
        assert_eq!(t.lanes[3].spans[0].row, 2);
    }

    #[test]
    fn span_tree_puts_children_under_parents_and_survives_a_loop() {
        let columns = cols(&[
            ("SpanID", "string"),
            ("ParentID", "string"),
            ("SpanName", "string"),
            ("StartTime", "datetime"),
        ]);
        let at = |i: usize| s(&format!("2024-01-01T00:00:0{i}Z"));
        let rows = vec![
            vec![s("b"), s("a"), s("child"), at(1)],
            vec![s("a"), s(""), s("root"), at(0)],
            vec![s("x"), s("y"), s("loop1"), at(2)],
            vec![s("y"), s("x"), s("loop2"), at(3)],
        ];
        let (t, _) = span_tree(&columns, &rows).unwrap();
        let lanes: Vec<_> = t
            .lanes
            .iter()
            .map(|l| (l.depth, l.label.as_str()))
            .collect();
        assert_eq!(
            lanes,
            [(0, "root"), (1, "child"), (0, "loop1"), (0, "loop2")]
        );
        assert!(span_tree(&columns[1..], &rows).is_none());
    }

    #[test]
    fn stacking_adds_up_and_fills_missing_points_with_zero() {
        let a = Series {
            name: "a".into(),
            points: vec![(0.0, Some(1.0)), (1.0, Some(3.0))],
        };
        let b = Series {
            name: "b".into(),
            points: vec![(1.0, Some(1.0))],
        };
        let plain = stack(&[&a, &b], false);
        assert_eq!(plain[1], [(0.0, 1.0, 1.0), (1.0, 3.0, 4.0)]);
        let percent = stack(&[&a, &b], true);
        assert_eq!(percent[1][1], (1.0, 75.0, 100.0));
    }

    fn series(name: &str, points: &[(f64, Option<f64>)]) -> Series {
        Series {
            name: name.into(),
            points: points.to_vec(),
        }
    }

    #[test]
    fn a_gap_splits_the_line_and_a_hidden_series_leaves_the_scale() {
        let points = Points {
            axis: XAxis::Number,
            series: vec![
                series(
                    "a",
                    &[
                        (0.0, Some(0.0)),
                        (1.0, Some(10.0)),
                        (2.0, None),
                        (4.0, Some(5.0)),
                    ],
                ),
                series("big", &[(0.0, Some(1000.0)), (4.0, Some(1000.0))]),
            ],
            anomalies: Vec::new(),
        };
        let spec = RenderSpec::new(RenderKind::Line);
        assert_eq!(plot(&spec, &points, &[])[0].y.max, 1000.0);
        let panels = plot(&spec, &points, &[1]);
        assert_eq!(panels[0].y.max, 10.0);
        assert_eq!(
            panels[0].marks,
            [
                Mark::Line {
                    series: 0,
                    points: vec![(0.0, 1.0), (0.25, 0.0)]
                },
                Mark::Dot {
                    series: 0,
                    x: 1.0,
                    y: 0.5
                }
            ]
        );
        assert!(plot(&spec, &points, &[0, 1]).is_empty());
        let mut split = spec.clone();
        split.split = YSplit::Panels;
        assert_eq!(plot(&split, &points, &[]).len(), 2);
    }

    #[test]
    fn bars_start_at_zero_and_lie_down_for_a_barchart() {
        let points = Points {
            axis: XAxis::Categories(vec![Category::Text("x".into()), Category::Text("y".into())]),
            series: vec![series("n", &[(0.0, Some(5.0)), (1.0, Some(10.0))])],
            anomalies: Vec::new(),
        };
        let bar = |kind| match plot(&RenderSpec::new(kind), &points, &[])[0].marks[0] {
            Mark::Bar { area, .. } => area,
            ref other => panic!("not a bar: {other:?}"),
        };
        let column = bar(RenderKind::Column);
        assert_eq!((column.y, column.h), (0.5, 0.5));
        let lying = bar(RenderKind::Bar);
        assert_eq!((lying.x, lying.w), (0.0, 0.5));
    }

    #[test]
    fn thinning_keeps_a_single_spike() {
        let mut points: Vec<(f64, f64)> = (0..50_000).map(|i| (f64::from(i), 0.0)).collect();
        points[31_337].1 = 99.0;
        let thinned = thin(points, |p| [p.1]);
        assert!(thinned.len() <= LINE_POINTS + 4);
        assert!(thinned.contains(&(31_337.0, 99.0)));
    }

    #[test]
    fn a_large_area_keeps_its_spikes_stacked_or_not() {
        let many = |spike: usize| -> Vec<(f64, Option<f64>)> {
            (0..50_000)
                .map(|i| (i as f64, Some(if i == spike { 99.0 } else { 1.0 })))
                .collect()
        };
        let points = Points {
            axis: XAxis::Number,
            series: vec![series("a", &many(31_337)), series("b", &many(12_345))],
            anomalies: Vec::new(),
        };
        for stacking in [Stacking::None, Stacking::Stacked] {
            let mut spec = RenderSpec::new(RenderKind::Area);
            spec.stacking = stacking;
            let panel = &plot(&spec, &points, &[])[0];
            for (index, spike) in [(0, 31_337.0), (1, 12_345.0)] {
                let area = panel.marks.iter().find_map(|mark| match mark {
                    Mark::Area { series, points } if *series == index => Some(points),
                    _ => None,
                });
                let area = area.expect("an area");
                assert!(area.len() <= LINE_POINTS + 6);
                let at = panel.x.at(spike) as f32;
                assert!(area.iter().any(|p| p.0 == at && p.2 - p.1 > 0.5));
            }
        }
    }

    #[test]
    fn an_area_breaks_at_a_missing_value() {
        let points = Points {
            axis: XAxis::Number,
            series: vec![series(
                "a",
                &[
                    (0.0, Some(1.0)),
                    (1.0, Some(2.0)),
                    (2.0, None),
                    (3.0, Some(4.0)),
                ],
            )],
            anomalies: Vec::new(),
        };
        let panel = &plot(&RenderSpec::new(RenderKind::Area), &points, &[])[0];
        assert!(matches!(
            panel.marks.as_slice(),
            [Mark::Area { points, .. }, Mark::Dot { .. }] if points.len() == 2
        ));
    }

    #[test]
    fn dots_left_out_of_a_scatter_chart_are_counted() {
        let columns = cols(&[("x", "long"), ("y", "long")]);
        let rows: Vec<Vec<CellValue>> = (0..30_000)
            .map(|i| vec![CellValue::I64(i), CellValue::I64(i)])
            .collect();
        let chart = build(&RenderSpec::new(RenderKind::Scatter), &columns, &rows).unwrap();
        assert_eq!(chart.notes, [ChartNote::DotsNotShown(15_000)]);
        let ChartBody::Points(points) = &chart.body else {
            panic!("points");
        };
        assert_eq!(plot(&chart.spec, points, &[])[0].marks.len(), 15_000);
    }

    #[test]
    fn a_log_scale_needs_values_above_zero() {
        let log = Scale::over(1.0, 1000.0, true);
        assert!((log.at(10.0) - 1.0 / 3.0).abs() < 1e-9);
        assert!((log.value(log.at(50.0)) - 50.0).abs() < 1e-6);
        assert_eq!(log.ticks(5).len(), 4);
        assert!(!Scale::over(0.0, 1000.0, true).log);
    }

    #[test]
    fn hover_reads_every_series_at_the_nearest_x() {
        let points = Points {
            axis: XAxis::Number,
            series: vec![
                series("a", &[(0.0, Some(1.0)), (5.0, Some(2.0))]),
                series("b", &[(5.0, Some(3.0)), (9.0, Some(4.0))]),
            ],
            anomalies: Vec::new(),
        };
        assert_eq!(
            values_near(&points, &[0, 1], 5.4),
            Some((5.0, vec![(0, 2.0), (1, 3.0)]))
        );
        assert_eq!(values_near(&points, &[], 5.4), None);
    }

    #[test]
    fn ticks_are_round_and_follow_the_display_zone() {
        assert_eq!(number_ticks(0.0, 10.0, 5), [0.0, 2.0, 4.0, 6.0, 8.0, 10.0]);
        assert_eq!(number_ticks(3.0, 3.0, 5), [3.0]);
        let start = time_ms("2024-01-01T00:00:00Z").unwrap();
        let (ticks, pattern) = time_ticks(start, start + 3.0 * DAY, 4, 2.0 * HOUR);
        assert_eq!(pattern, "%Y-%m-%d");
        assert_eq!(ticks[0], start + 22.0 * HOUR);
        let (months, pattern) = time_ticks(start, start + 365.0 * DAY, 12, 0.0);
        assert_eq!(pattern, "%Y-%m");
        assert_eq!(months[0], start);
        assert!(months.contains(&time_ms("2024-04-01").unwrap()));
    }

    #[test]
    fn treemap_areas_match_their_values() {
        let slices: Vec<_> = [6.0, 3.0, 1.0]
            .iter()
            .map(|v| Slice {
                label: String::new(),
                value: *v,
            })
            .collect();
        let rects = treemap(&slices, 1.6);
        for (rect, slice) in rects.iter().zip(&slices) {
            assert!((rect.w * rect.h - slice.value / 10.0).abs() < 1e-9);
        }
    }

    #[test]
    fn groups_keep_null_apart_and_whole_sums_exact() {
        let columns = cols(&[("State", "string"), ("n", "long")]);
        let big = i64::MAX - 1;
        let rows = vec![
            vec![s("TX"), CellValue::I64(big)],
            vec![s("TX"), CellValue::I64(1)],
            vec![CellValue::Null, CellValue::Null],
            vec![s(""), CellValue::I64(4)],
        ];
        let out = group_by(&columns, &rows, 0);
        assert_eq!(out.rows.len(), 3);
        assert_eq!(out.integer(0, &["count_"]), Some(2));
        assert_eq!(out.cell(0, &["sum_n"]), Some(&CellValue::I64(i64::MAX)));
        assert_eq!(out.cell(1, &["sum_n"]), Some(&CellValue::Null));
    }

    #[test]
    fn a_spec_survives_being_saved() {
        let mut spec = RenderSpec::new(RenderKind::Anomaly);
        spec.y_columns = vec!["it's, odd".into()];
        spec.y_max = Some(1.5);
        let json = serde_json::to_string(&spec).unwrap();
        assert_eq!(serde_json::from_str::<RenderSpec>(&json).unwrap(), spec);
    }
}
