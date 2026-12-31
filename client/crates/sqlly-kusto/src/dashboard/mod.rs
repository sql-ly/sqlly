//! Dashboards of KQL tiles: the document, how filter values reach a query,
//! refresh timing, conditional formatting, alerts, and reading and writing
//! the Azure Data Explorer web UI's dashboard files. Pure: the app runs the
//! text [`Binding::bind`] returns and hands the result back.

pub mod adx;
mod alert;
mod bind;
mod format;
mod refresh;
pub mod schedule;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use alert::{Alert, AlertState, AlertWatch, Compare, Notice, Reading, UnknownReason};
pub use bind::{
    BindError, Binding, BoundQuery, OptionList, ParamValue, cell_text, choices_from,
    parse_datetime, typed, uses_variable,
};
pub use format::{
    ApplyTo, ColorRule, Condition, ConditionOp, Paint, RuleColor, RuleKind, Theme, matching_rule,
    paint,
};
pub use refresh::{AutoRefresh, Clock, REFRESH_CHOICES, REFRESH_FLOOR_SECS, Standing, standing};

/// Marks a dashboard file SQLLY wrote.
pub const FORMAT: &str = "sqlly.kusto-dashboard";
/// Raised when an older SQLLY could misread the file.
pub const FORMAT_VERSION: u32 = 1;
/// Grid columns of a dashboard: what the web UI's published files span.
pub const GRID_COLUMNS: u32 = 24;
/// Widest grid and tallest tile accepted from a file.
const MAX_CELLS: u32 = 1_000;

pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn yes() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Dashboard {
    pub format: String,
    pub format_version: u32,
    pub id: String,
    pub title: String,
    /// Columns the tiles' `x` and `width` count in.
    pub grid_columns: u32,
    #[serde(default)]
    pub sources: Vec<DataSource>,
    #[serde(default)]
    pub base_queries: Vec<BaseQuery>,
    pub pages: Vec<Page>,
    #[serde(default)]
    pub parameters: Vec<Parameter>,
    #[serde(default)]
    pub tiles: Vec<Tile>,
    #[serde(default)]
    pub refresh: AutoRefresh,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub id: String,
    /// Empty when the user has not named the page.
    pub name: String,
}

/// Where a tile's query runs. Without a cluster it is the connection the
/// dashboard is opened from.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DataSource {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
}

/// A query other queries read by name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaseQuery {
    pub id: String,
    pub variable: String,
    pub query: String,
}

/// Which data source a query uses: a fixed one, or the one chosen in a data
/// source parameter.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceRef {
    /// The connection the dashboard is opened from.
    #[default]
    Connection,
    Source {
        id: String,
    },
    Parameter {
        id: String,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visual {
    #[default]
    Table,
    /// One figure from the first row.
    Stat,
    /// One figure per row.
    MultiStat,
    Markdown,
    /// A line over time.
    TimeChart,
    Line,
    Area,
    StackedArea,
    Column,
    StackedColumn,
    Bar,
    StackedBar,
    Scatter,
    Pie,
    Donut,
    Heatmap,
    Funnel,
}

impl Visual {
    pub const ALL: [Self; 17] = [
        Self::Table,
        Self::Stat,
        Self::MultiStat,
        Self::Markdown,
        Self::TimeChart,
        Self::Line,
        Self::Area,
        Self::StackedArea,
        Self::Column,
        Self::StackedColumn,
        Self::Bar,
        Self::StackedBar,
        Self::Scatter,
        Self::Pie,
        Self::Donut,
        Self::Heatmap,
        Self::Funnel,
    ];

    pub fn is_chart(self) -> bool {
        !matches!(
            self,
            Self::Table | Self::Stat | Self::MultiStat | Self::Markdown
        )
    }

    /// Whether the tile runs a query at all.
    pub fn has_query(self) -> bool {
        self != Self::Markdown
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// How a chart or figure reads its columns. An absent column is chosen from
/// the result's shape.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VisualOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub y: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
    /// The figure of a stat, or the measure of a heatmap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The label of a multi stat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_max: Option<f64>,
    /// Values marked with a line across the chart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<f64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hide_legend: bool,
}

/// A click on a value of `column` sets `parameter` to it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrossFilter {
    pub column: String,
    /// The parameter's id.
    pub parameter: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tile {
    pub id: String,
    pub page: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hide_title: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub visual: Visual,
    pub place: Place,
    #[serde(default)]
    pub source: SourceRef,
    /// KQL, or the text of a Markdown tile.
    pub text: String,
    #[serde(default)]
    pub options: VisualOptions,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub color_rules: Vec<ColorRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_filters: Vec<CrossFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert: Option<Alert>,
}

impl Tile {
    pub fn new(page: impl Into<String>, visual: Visual) -> Self {
        Self {
            id: new_id(),
            page: page.into(),
            title: String::new(),
            hide_title: false,
            description: String::new(),
            visual,
            place: Place {
                x: 0,
                y: 0,
                width: GRID_COLUMNS / 2,
                height: 6,
            },
            source: SourceRef::Connection,
            text: String::new(),
            options: VisualOptions::default(),
            color_rules: Vec::new(),
            cross_filters: Vec::new(),
            alert: None,
        }
    }
}

/// The KQL type a parameter is passed as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    #[default]
    String,
    Int,
    Long,
    Real,
    Decimal,
    Bool,
    Datetime,
}

impl ValueType {
    pub const ALL: [Self; 7] = [
        Self::String,
        Self::Int,
        Self::Long,
        Self::Real,
        Self::Decimal,
        Self::Bool,
        Self::Datetime,
    ];

    /// The KQL keyword, which is also the name the web UI's files use.
    pub fn keyword(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Int => "int",
            Self::Long => "long",
            Self::Real => "real",
            Self::Decimal => "decimal",
            Self::Bool => "bool",
            Self::Datetime => "datetime",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeUnit {
    Minutes,
    Hours,
    Days,
    Weeks,
    Months,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimeRange {
    /// The last `count` units, up to the moment of the refresh.
    Last { count: u32, unit: TimeUnit },
    /// Milliseconds since 1970, UTC.
    Fixed { start_ms: i64, end_ms: i64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Choice {
    pub fn label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.value)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Choices {
    Fixed {
        values: Vec<Choice>,
    },
    Query {
        query: String,
        #[serde(default)]
        source: SourceRef,
        /// The first column when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value_column: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label_column: Option<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "values", rename_all = "snake_case")]
pub enum Selection {
    /// Nothing chosen: queries that use the parameter wait.
    #[default]
    None,
    All,
    /// The first value of the list.
    First,
    Values(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ParamKind {
    TimeRange {
        begin: String,
        end: String,
        default: TimeRange,
    },
    /// An empty text reaches the query as an empty value.
    FreeText {
        variable: String,
        value_type: ValueType,
        #[serde(default)]
        default: String,
    },
    Select {
        variable: String,
        value_type: ValueType,
        #[serde(default)]
        multi: bool,
        #[serde(default)]
        include_all: bool,
        /// "All" reaches the query as null, which the query tests with
        /// `isempty()`. Otherwise as every value of the list.
        #[serde(default = "yes")]
        all_is_null: bool,
        choices: Choices,
        #[serde(default)]
        default: Selection,
    },
    DataSource {
        /// The default data source's id.
        default: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Parameter {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The pages that show it; every page when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<Vec<String>>,
    pub kind: ParamKind,
}

impl Parameter {
    /// The names a query uses it by.
    pub fn variables(&self) -> Vec<&str> {
        match &self.kind {
            ParamKind::TimeRange { begin, end, .. } => vec![begin.as_str(), end.as_str()],
            ParamKind::FreeText { variable, .. } | ParamKind::Select { variable, .. } => {
                vec![variable.as_str()]
            }
            ParamKind::DataSource { .. } => Vec::new(),
        }
    }

    pub fn shown_on(&self, page: &str) -> bool {
        self.pages
            .as_ref()
            .is_none_or(|pages| pages.iter().any(|p| p == page))
    }

    pub fn default_value(&self) -> ParamValue {
        match &self.kind {
            ParamKind::TimeRange { default, .. } => ParamValue::Range(*default),
            ParamKind::FreeText { default, .. } => ParamValue::Text(default.clone()),
            ParamKind::Select { default, .. } => ParamValue::Selection(default.clone()),
            ParamKind::DataSource { default } => ParamValue::Source(default.clone()),
        }
    }
}

/// Why a dashboard file was not opened.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum OpenError {
    #[error("not JSON: {0}")]
    Json(String),
    #[error("not a dashboard file")]
    NotADashboard,
    #[error("written by a newer version ({0})")]
    Newer(u32),
}

impl Dashboard {
    /// One page and the time range filter the web UI also starts with.
    pub fn new(title: impl Into<String>, range_label: impl Into<String>) -> Self {
        Self {
            format: FORMAT.to_string(),
            format_version: FORMAT_VERSION,
            id: new_id(),
            title: title.into(),
            grid_columns: GRID_COLUMNS,
            sources: Vec::new(),
            base_queries: Vec::new(),
            pages: vec![Page {
                id: new_id(),
                name: String::new(),
            }],
            parameters: vec![Parameter {
                id: new_id(),
                label: range_label.into(),
                description: String::new(),
                pages: None,
                kind: ParamKind::TimeRange {
                    begin: "_startTime".to_string(),
                    end: "_endTime".to_string(),
                    default: TimeRange::Last {
                        count: 1,
                        unit: TimeUnit::Days,
                    },
                },
            }],
            tiles: Vec::new(),
            refresh: AutoRefresh::default(),
        }
    }

    /// Read a file [`Self::to_json`] wrote. The web UI's own files go
    /// through [`adx::import`].
    pub fn from_json(text: &str) -> Result<Self, OpenError> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| OpenError::Json(e.to_string()))?;
        if value.get("format").and_then(|f| f.as_str()) != Some(FORMAT) {
            return Err(OpenError::NotADashboard);
        }
        let version = value
            .get("format_version")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if version > u64::from(FORMAT_VERSION) {
            return Err(OpenError::Newer(u32::try_from(version).unwrap_or(u32::MAX)));
        }
        let mut dashboard: Self =
            serde_json::from_value(value).map_err(|e| OpenError::Json(e.to_string()))?;
        dashboard.repair();
        Ok(dashboard)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// Bring a hand-edited file within what the views assume: at least one
    /// page, every tile on a page that exists, and places inside the grid.
    pub fn repair(&mut self) {
        self.grid_columns = self.grid_columns.clamp(1, MAX_CELLS);
        if self.pages.is_empty() {
            self.pages.push(Page {
                id: new_id(),
                name: String::new(),
            });
        }
        let first = self.pages[0].id.clone();
        let columns = self.grid_columns;
        for tile in &mut self.tiles {
            if !self.pages.iter().any(|p| p.id == tile.page) {
                tile.page = first.clone();
            }
            tile.place = tile.place.within(columns);
        }
    }

    pub fn tile(&self, id: &str) -> Option<&Tile> {
        self.tiles.iter().find(|t| t.id == id)
    }

    pub fn tile_mut(&mut self, id: &str) -> Option<&mut Tile> {
        self.tiles.iter_mut().find(|t| t.id == id)
    }

    pub fn parameter(&self, id: &str) -> Option<&Parameter> {
        self.parameters.iter().find(|p| p.id == id)
    }

    pub fn source(&self, id: &str) -> Option<&DataSource> {
        self.sources.iter().find(|s| s.id == id)
    }

    /// Put `tile` below everything on its page.
    pub fn add_tile(&mut self, mut tile: Tile) {
        tile.place.y = self.page_bottom(&tile.page);
        tile.place.x = 0;
        tile.place = tile.place.within(self.grid_columns);
        self.tiles.push(tile);
    }

    fn page_bottom(&self, page: &str) -> u32 {
        self.tiles
            .iter()
            .filter(|t| t.page == page)
            .map(|t| t.place.y + t.place.height)
            .max()
            .unwrap_or(0)
    }

    /// Move or resize a tile, pushing down the tiles it would cover.
    pub fn set_place(&mut self, id: &str, place: Place) {
        let place = place.within(self.grid_columns);
        let Some(tile) = self.tile_mut(id) else {
            return;
        };
        tile.place = place;
        let page = tile.page.clone();
        let mut order: Vec<usize> = (0..self.tiles.len())
            .filter(|&i| self.tiles[i].page == page && self.tiles[i].id != id)
            .collect();
        order.sort_by_key(|&i| (self.tiles[i].place.y, self.tiles[i].place.x));
        let mut settled = vec![place];
        for i in order {
            let mut next = self.tiles[i].place;
            while let Some(hit) = settled.iter().find(|p| p.overlaps(&next)) {
                next.y = hit.y + hit.height;
            }
            self.tiles[i].place = next;
            settled.push(next);
        }
    }

    /// Remove a page and its tiles. The last page stays.
    pub fn remove_page(&mut self, id: &str) {
        if self.pages.len() < 2 {
            return;
        }
        self.pages.retain(|p| p.id != id);
        self.tiles.retain(|t| t.page != id);
        for parameter in &mut self.parameters {
            if let Some(pages) = &mut parameter.pages {
                pages.retain(|p| p != id);
            }
        }
    }

    /// Remove a parameter and the clicks that set it. A query still using
    /// its variable then fails in the service's own words.
    pub fn remove_parameter(&mut self, id: &str) {
        self.parameters.retain(|p| p.id != id);
        for tile in &mut self.tiles {
            tile.cross_filters.retain(|c| c.parameter != id);
        }
    }

    /// A copy with its own id, so saving it never overwrites the original.
    pub fn duplicate(&self, title: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            title: title.into(),
            ..self.clone()
        }
    }
}

impl Place {
    fn within(self, columns: u32) -> Self {
        let width = self.width.clamp(1, columns);
        Self {
            x: self.x.min(columns - width),
            y: self.y.min(MAX_CELLS * 10),
            width,
            height: self.height.clamp(1, MAX_CELLS),
        }
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_round_trips_and_a_newer_one_is_refused() {
        let mut dashboard = Dashboard::new("Storms", "Time range");
        let page = dashboard.pages[0].id.clone();
        let mut tile = Tile::new(page, Visual::Stat);
        tile.text = "StormEvents | count".into();
        tile.alert = Some(Alert::default());
        dashboard.add_tile(tile);
        let text = dashboard.to_json();
        assert_eq!(Dashboard::from_json(&text), Ok(dashboard));
        let newer = text.replace("\"format_version\": 1", "\"format_version\": 9");
        assert_eq!(Dashboard::from_json(&newer), Err(OpenError::Newer(9)));
        assert_eq!(
            Dashboard::from_json(r#"{"tiles":[]}"#),
            Err(OpenError::NotADashboard)
        );
    }

    #[test]
    fn moving_a_tile_never_leaves_two_in_one_place() {
        let mut dashboard = Dashboard::new("d", "t");
        let page = dashboard.pages[0].id.clone();
        for _ in 0..4 {
            dashboard.add_tile(Tile::new(page.clone(), Visual::Table));
        }
        let last = dashboard.tiles[3].id.clone();
        dashboard.set_place(
            &last,
            Place {
                x: 4,
                y: 1,
                width: 40,
                height: 5,
            },
        );
        assert_eq!(dashboard.tiles[3].place.width, GRID_COLUMNS);
        for (i, a) in dashboard.tiles.iter().enumerate() {
            for b in &dashboard.tiles[i + 1..] {
                assert!(!a.place.overlaps(&b.place), "{:?} {:?}", a.place, b.place);
            }
        }
    }

    #[test]
    fn a_damaged_file_still_shows_every_tile() {
        let mut dashboard = Dashboard::new("d", "t");
        let mut tile = Tile::new("gone", Visual::Table);
        tile.place.x = 900;
        dashboard.tiles.push(tile);
        dashboard.grid_columns = 0;
        dashboard.repair();
        assert_eq!(dashboard.tiles[0].page, dashboard.pages[0].id);
        assert_eq!(dashboard.tiles[0].place.x, 0);
    }
}
