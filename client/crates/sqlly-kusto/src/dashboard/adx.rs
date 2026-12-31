//! Dashboard files of the Azure Data Explorer web UI and Fabric Real-Time
//! Dashboards.
//!
//! The format is published as JSON schemas, one per version, at
//! `https://dataexplorer.azure.com/static/d/schema/<version>/dashboard.json`
//! (with `tile.json`, `query.json`, `parameter.json` and `dataSource.json`
//! beside it). Files are read leniently, from version 20 on; every part
//! SQLLY does not use is reported, never dropped in silence.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::bind::uses_variable;
use super::{
    ApplyTo, AutoRefresh, BaseQuery, Choice, Choices, ColorRule, Condition, ConditionOp,
    CrossFilter, Dashboard, DataSource, FORMAT, FORMAT_VERSION, GRID_COLUMNS, OpenError, Page,
    ParamKind, Parameter, Place, REFRESH_FLOOR_SECS, RuleColor, RuleKind, Selection, SourceRef,
    Theme, Tile, TimeRange, TimeUnit, ValueType, Visual, VisualOptions,
};

/// The schema version [`export`] writes. The web UI reads older versions
/// than its own, so this is one it has long left behind.
pub const EXPORT_VERSION: &str = "60";
/// The newest version whose schema SQLLY was checked against.
const NEWEST_KNOWN: u64 = 90;

/// Where in a dashboard a problem sits.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum At {
    Dashboard,
    Tile(String),
    Parameter(String),
    Source(String),
}

/// One thing the other side cannot hold.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum What {
    /// The file is of a version SQLLY has not been checked against.
    NewerSchema(String),
    /// Automatic refresh was faster than SQLLY allows.
    RefreshRaised(String),
    /// Refresh when the data changes, which SQLLY does on a timer.
    LiveUpdates,
    /// The tile's kind of visual, and that it is shown as another one.
    Visual {
        name: String,
        shown: &'static str,
    },
    /// A setting, by its name in the file.
    Setting(String),
    Drillthrough,
    /// A part of a conditional formatting rule, by its name in the file.
    RulePart(String),
    /// Only the first series column is used.
    ExtraSeries,
    /// The query, data source, parameter or page something points to is not
    /// in the file.
    Missing(&'static str),
    /// A parameter or data source of a kind SQLLY does not know.
    Kind(String),
    /// A base query reads another data source than the tile using it.
    BaseSource(String),
    /// Export: SQLLY's alert has no counterpart.
    Alert,
    /// Export: a variable name the web UI refuses.
    Variable(String),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Issue {
    pub what: What,
    pub at: At,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Imported {
    pub dashboard: Dashboard,
    /// Sorted, each once.
    pub issues: Vec<Issue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Exported {
    pub json: String,
    pub issues: Vec<Issue>,
}

#[derive(Default)]
struct Issues(BTreeSet<Issue>);

impl Issues {
    fn add(&mut self, at: &At, what: What) {
        self.0.insert(Issue {
            what,
            at: at.clone(),
        });
    }

    fn setting(&mut self, at: &At, name: &str) {
        self.add(at, What::Setting(name.to_string()));
    }
}

/// Whether `text` looks like a web UI dashboard rather than SQLLY's own.
pub fn is_adx(value: &Value) -> bool {
    value.get("schema_version").is_some()
        && value.get("tiles").is_some_and(Value::is_array)
        && value.get("pages").is_some_and(Value::is_array)
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn list<'v>(value: &'v Value, key: &str) -> &'v [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// A value that may be chosen from the data: `null`, or in older files
/// `{"type": "infer"}` and `{"type": "specified", "value": …}`.
fn specified(value: Option<&Value>) -> Option<&Value> {
    let value = value?;
    let value = match value.get("type").and_then(Value::as_str) {
        Some("infer") => return None,
        Some("specified") => value.get("value")?,
        _ => value,
    };
    match value {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::Array(items) if items.is_empty() => None,
        other => Some(other),
    }
}

fn column(options: &Value, key: &str) -> Option<String> {
    specified(options.get(key))?.as_str().map(str::to_string)
}

fn columns(options: &Value, key: &str) -> Vec<String> {
    match specified(options.get(key)) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(one)) => vec![one.clone()],
        _ => Vec::new(),
    }
}

/// A string, number or boolean as the text SQLLY keeps values in.
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn interval_secs(text: &str) -> Option<u64> {
    let (count, unit) = text.split_at_checked(text.len().checked_sub(1)?)?;
    let count: u64 = count.parse().ok()?;
    let unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return None,
    };
    count.checked_mul(unit)
}

/// Report every key of `value` that is not in `known` and holds something.
fn unknown_keys(value: &Value, known: &[&str], at: &At, issues: &mut Issues) {
    for (key, item) in value.as_object().into_iter().flatten() {
        if !known.contains(&key.as_str()) && !is_nothing(item) {
            issues.setting(at, key);
        }
    }
}

fn is_nothing(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => {
            map.is_empty() || map.get("type").and_then(Value::as_str) == Some("infer")
        }
        _ => false,
    }
}

/// Read a dashboard the web UI saved.
pub fn import(file: &str) -> Result<Imported, OpenError> {
    let file = file.trim_start_matches('\u{feff}');
    let root: Value = serde_json::from_str(file).map_err(|e| OpenError::Json(e.to_string()))?;
    if !is_adx(&root) {
        return Err(OpenError::NotADashboard);
    }
    let mut issues = Issues::default();
    let here = At::Dashboard;
    let version = root.get("schema_version").and_then(scalar);
    let version_number: Option<u64> = version.as_deref().and_then(|v| v.parse().ok());
    if version_number.is_none_or(|v| v > NEWEST_KNOWN) {
        issues.add(&here, What::NewerSchema(version.unwrap_or_default()));
    }
    unknown_keys(
        &root,
        &[
            "$schema",
            "schema_version",
            "id",
            "title",
            "eTag",
            "pagesNavWidth",
            "autoRefresh",
            "changeDetection",
            "baseQueries",
            "dataSources",
            "pages",
            "tiles",
            "parameters",
            "queries",
        ],
        &here,
        &mut issues,
    );
    if root
        .get("changeDetection")
        .is_some_and(|c| text(c, "kind") == "liveUpdates")
    {
        issues.add(&here, What::LiveUpdates);
    }

    let sources: Vec<DataSource> = list(&root, "dataSources")
        .iter()
        .map(|s| source(s, &mut issues))
        .collect();
    let pages: Vec<Page> = list(&root, "pages")
        .iter()
        .map(|p| Page {
            id: text(p, "id"),
            name: text(p, "name"),
        })
        .collect();
    let queries: BTreeMap<String, &Value> = list(&root, "queries")
        .iter()
        .map(|q| (text(q, "id"), q))
        .collect();
    let mut base_sources = Vec::new();
    let mut base_queries = Vec::new();
    for base in list(&root, "baseQueries") {
        let variable = text(base, "variableName");
        let Some(query) = queries.get(&text(base, "queryId")) else {
            issues.add(&here, What::Missing("query"));
            continue;
        };
        base_sources.push((variable.clone(), source_ref(query)));
        base_queries.push(BaseQuery {
            id: text(base, "id"),
            variable,
            query: text(query, "text"),
        });
    }
    let reader = Reader {
        queries,
        bases: list(&root, "baseQueries"),
        parameters: list(&root, "parameters")
            .iter()
            .map(|p| text(p, "id"))
            .collect(),
        spelled_out_all: root.get("queries").is_some(),
    };
    let parameters: Vec<Parameter> = list(&root, "parameters")
        .iter()
        .filter_map(|p| reader.parameter(p, &mut issues))
        .collect();
    let tiles: Vec<Tile> = list(&root, "tiles")
        .iter()
        .map(|t| reader.tile(t, &mut issues))
        .collect();

    for tile in &tiles {
        let at = At::Tile(tile.title.clone());
        if !pages.iter().any(|p| p.id == tile.page) {
            issues.add(&at, What::Missing("page"));
        }
        if let SourceRef::Source { id } = &tile.source
            && !sources.iter().any(|s| s.id == *id)
        {
            issues.add(&at, What::Missing("dataSource"));
        }
        for (variable, source) in &base_sources {
            if tile.visual.has_query()
                && *source != tile.source
                && uses_variable(&tile.text, variable)
            {
                issues.add(&at, What::BaseSource(variable.clone()));
            }
        }
    }

    let mut dashboard = Dashboard {
        format: FORMAT.to_string(),
        format_version: FORMAT_VERSION,
        // A fresh id: opening the same file twice must not replace a
        // dashboard the user has edited since.
        id: super::new_id(),
        title: text(&root, "title"),
        grid_columns: GRID_COLUMNS,
        sources,
        base_queries,
        pages,
        parameters,
        tiles,
        refresh: refresh(&root, &mut issues),
    };
    let widest = dashboard
        .tiles
        .iter()
        .map(|t| t.place.x.saturating_add(t.place.width))
        .max()
        .unwrap_or(0);
    dashboard.grid_columns = dashboard.grid_columns.max(widest);
    dashboard.repair();
    Ok(Imported {
        dashboard,
        issues: issues.0.into_iter().collect(),
    })
}

fn refresh(root: &Value, issues: &mut Issues) -> AutoRefresh {
    let Some(value) = root.get("autoRefresh") else {
        return AutoRefresh::default();
    };
    let enabled = value.get("enabled").and_then(Value::as_bool) == Some(true);
    let mut read = |key: &str, otherwise: u64| {
        let asked = text(value, key);
        let Some(secs) = interval_secs(&asked) else {
            return otherwise;
        };
        if enabled && secs < REFRESH_FLOOR_SECS {
            issues.add(&At::Dashboard, What::RefreshRaised(asked));
        }
        secs.max(REFRESH_FLOOR_SECS)
    };
    let min_secs = read("minInterval", REFRESH_FLOOR_SECS);
    let every_secs = read("defaultInterval", AutoRefresh::default().every_secs).max(min_secs);
    AutoRefresh {
        enabled,
        every_secs,
        min_secs,
    }
}

fn source(value: &Value, issues: &mut Issues) -> DataSource {
    let name = text(value, "name");
    let at = At::Source(name.clone());
    let kind = text(value, "kind");
    if !matches!(kind.as_str(), "manual-kusto" | "kusto-trident") {
        issues.add(&at, What::Kind(kind));
    }
    unknown_keys(
        value,
        &[
            "id",
            "name",
            "kind",
            "scopeId",
            "clusterUri",
            "database",
            "workspace",
        ],
        &at,
        issues,
    );
    // Without an address the tile must not run on whatever is open, so the
    // empty cluster stays and matches nothing.
    DataSource {
        id: text(value, "id"),
        name,
        cluster: Some(without_credentials(&text(value, "clusterUri"))),
        database: Some(text(value, "database")).filter(|d| !d.is_empty()),
    }
}

/// `address` without a user name or password someone put in it: dashboard
/// files are passed around.
fn without_credentials(address: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(address) else {
        return address.to_string();
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return address.to_string();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.to_string()
}

/// The data source of a query object, new (`dataSource`) or old
/// (`dataSourceId`).
fn source_ref(value: &Value) -> SourceRef {
    if let Some(source) = value.get("dataSource").filter(|s| s.is_object()) {
        if text(source, "kind") == "parameter" {
            return SourceRef::Parameter {
                id: text(source, "parameterId"),
            };
        }
        return SourceRef::Source {
            id: text(source, "dataSourceId"),
        };
    }
    SourceRef::Source {
        id: text(value, "dataSourceId"),
    }
}

struct Reader<'v> {
    queries: BTreeMap<String, &'v Value>,
    bases: &'v [Value],
    parameters: BTreeSet<String>,
    /// Files with a `queries` list say how "All" is passed (`allIsNull`,
    /// false when absent); older ones always pass null.
    spelled_out_all: bool,
}

impl Reader<'_> {
    /// The query of a tile or a value list: a reference into `queries`, a
    /// base query by itself, an inline object, or plain text.
    fn query(&self, holder: &Value) -> Option<(String, SourceRef)> {
        if let Some(reference) = holder.get("queryRef") {
            if text(reference, "kind") == "baseQuery" {
                let id = text(reference, "baseQueryId");
                let base = self.bases.iter().find(|b| text(b, "id") == id)?;
                let query = self.queries.get(&text(base, "queryId"))?;
                let name = crate::text::entity(&text(base, "variableName"));
                return Some((name, source_ref(query)));
            }
            let query = self.queries.get(&text(reference, "queryId"))?;
            return Some((text(query, "text"), source_ref(query)));
        }
        match holder.get("query")? {
            Value::String(query) => Some((query.clone(), source_ref(holder))),
            query => Some((text(query, "text"), source_ref(query))),
        }
    }

    fn parameter(&self, value: &Value, issues: &mut Issues) -> Option<Parameter> {
        let label = text(value, "displayName");
        let at = At::Parameter(label.clone());
        let kind_name = text(value, "kind");
        unknown_keys(
            value,
            &[
                "id",
                "displayName",
                "description",
                "kind",
                "showOnPages",
                "beginVariableName",
                "endVariableName",
                "defaultValue",
                "variableName",
                "selectionType",
                "includeAllOption",
                "allIsNull",
                "dataSource",
            ],
            &at,
            issues,
        );
        let default = value.get("defaultValue").cloned().unwrap_or(Value::Null);
        let kind = match kind_name.as_str() {
            "duration" => ParamKind::TimeRange {
                begin: text(value, "beginVariableName"),
                end: text(value, "endVariableName"),
                default: time_range(&default),
            },
            "dataSource" => {
                if value
                    .pointer("/dataSource/values/kind")
                    .and_then(Value::as_str)
                    == Some("selection")
                {
                    issues.setting(&at, "dataSource.values");
                }
                ParamKind::DataSource {
                    default: text(&default, "dataSourceId"),
                }
            }
            _ => match value_type(&kind_name) {
                Some(value_type) => self.basic(value, value_type, &default, &at, issues),
                None => {
                    issues.add(&at, What::Kind(kind_name));
                    return None;
                }
            },
        };
        let pages = value
            .get("showOnPages")
            .filter(|s| text(s, "kind") == "selection")
            .map(|s| {
                list(s, "pageIds")
                    .iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            });
        Some(Parameter {
            id: text(value, "id"),
            label,
            description: text(value, "description"),
            pages,
            kind,
        })
    }

    fn basic(
        &self,
        value: &Value,
        value_type: ValueType,
        default: &Value,
        at: &At,
        issues: &mut Issues,
    ) -> ParamKind {
        let variable = text(value, "variableName");
        let selection = text(value, "selectionType");
        if selection == "freetext" {
            return ParamKind::FreeText {
                variable,
                value_type,
                default: default.get("value").and_then(scalar).unwrap_or_default(),
            };
        }
        let source = value.get("dataSource").cloned().unwrap_or(Value::Null);
        let choices = if text(&source, "kind") == "static" {
            Choices::Fixed {
                values: list(&source, "values")
                    .iter()
                    .filter_map(|v| {
                        Some(Choice {
                            value: scalar(v.get("value")?)?,
                            label: Some(text(v, "displayText")).filter(|l| !l.is_empty()),
                        })
                    })
                    .collect(),
            }
        } else {
            if source.get("autoReset").and_then(Value::as_bool) == Some(true) {
                issues.setting(at, "autoReset");
            }
            let (query, reference) = self.query(&source).unwrap_or_else(|| {
                issues.add(at, What::Missing("query"));
                Default::default()
            });
            let named = |key: &str| {
                source
                    .get("columns")
                    .map(|c| text(c, key))
                    .filter(|c| !c.is_empty())
            };
            Choices::Query {
                query,
                source: reference,
                value_column: named("value"),
                label_column: named("label"),
            }
        };
        ParamKind::Select {
            variable,
            value_type,
            multi: matches!(selection.as_str(), "array" | "multi"),
            include_all: matches!(selection.as_str(), "single-all" | "multi")
                || value.get("includeAllOption").and_then(Value::as_bool) == Some(true),
            all_is_null: value
                .get("allIsNull")
                .and_then(Value::as_bool)
                .unwrap_or(!self.spelled_out_all),
            choices,
            default: match text(default, "kind").as_str() {
                "all" => Selection::All,
                "query-result" => Selection::First,
                "value" => default
                    .get("value")
                    .and_then(scalar)
                    .map_or(Selection::None, |v| Selection::Values(vec![v])),
                "values" => {
                    Selection::Values(list(default, "values").iter().filter_map(scalar).collect())
                }
                _ => Selection::None,
            },
        }
    }

    fn tile(&self, value: &Value, issues: &mut Issues) -> Tile {
        let title = text(value, "title");
        let at = At::Tile(title.clone());
        let options = value.get("visualOptions").cloned().unwrap_or(Value::Null);
        unknown_keys(
            value,
            &[
                "id",
                "title",
                "hideTitle",
                "description",
                "layout",
                "pageId",
                "visualType",
                "visualOptions",
                "markdownText",
                "queryRef",
                "query",
                "dataSourceId",
                "usedParamVariables",
            ],
            &at,
            issues,
        );
        let name = text(value, "visualType");
        let (visual, exact) = visual(&name, text(&options, "pie__kind") == "donut");
        if !exact {
            issues.add(
                &at,
                What::Visual {
                    name,
                    shown: visual_name(visual),
                },
            );
        }
        let (body, source) = if visual == Visual::Markdown {
            let written = text(value, "markdownText");
            let body = if written.is_empty() {
                self.query(value).map(|q| q.0).unwrap_or_default()
            } else {
                written
            };
            (body, SourceRef::Connection)
        } else {
            self.query(value).unwrap_or_else(|| {
                issues.add(&at, What::Missing("query"));
                Default::default()
            })
        };
        let at_cell = |key: &str, otherwise: u32| {
            value
                .pointer(&format!("/layout/{key}"))
                .and_then(Value::as_f64)
                .map_or(otherwise, |n| n.clamp(0.0, 10_000.0) as u32)
        };
        unsupported_options(&options, visual, &at, issues);
        Tile {
            id: text(value, "id"),
            page: text(value, "pageId"),
            hide_title: value.get("hideTitle").and_then(Value::as_bool) == Some(true)
                || options.get("hideTileTitle").and_then(Value::as_bool) == Some(true),
            title,
            description: text(value, "description"),
            visual,
            place: Place {
                x: at_cell("x", 0),
                y: at_cell("y", 0),
                width: at_cell("width", 6).max(1),
                height: at_cell("height", 6).max(1),
            },
            source,
            text: body,
            color_rules: color_rules(&options, &at, issues),
            cross_filters: self.cross_filters(&options, &at, issues),
            options: visual_options(&options, &at, issues),
            alert: None,
        }
    }

    fn cross_filters(&self, options: &Value, at: &At, issues: &mut Issues) -> Vec<CrossFilter> {
        if options.get("crossFilterDisabled").and_then(Value::as_bool) == Some(true) {
            return Vec::new();
        }
        let items: Vec<&Value> = match options.get("crossFilter") {
            Some(Value::Array(items)) => items.iter().collect(),
            // One object with `dimensionId` in the oldest files.
            Some(one @ Value::Object(_)) => vec![one],
            _ => Vec::new(),
        };
        let mut found = Vec::new();
        for item in items {
            if item.get("disabled").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let interaction = text(item, "interaction");
            if !matches!(interaction.as_str(), "" | "column") {
                issues.setting(at, &format!("crossFilter {interaction}"));
                continue;
            }
            let property = Some(text(item, "property"))
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| text(item, "dimensionId"));
            let parameter = text(item, "parameterId");
            if property.is_empty() || !self.parameters.contains(&parameter) {
                issues.add(at, What::Missing("parameter"));
                continue;
            }
            found.push(CrossFilter {
                column: property,
                parameter,
            });
        }
        found
    }
}

fn time_range(value: &Value) -> TimeRange {
    let number = |key: &str| value.get(key).and_then(Value::as_f64);
    if text(value, "kind") == "fixed"
        && let (Some(start), Some(end)) = (number("start"), number("end"))
    {
        return TimeRange::Fixed {
            start_ms: start as i64,
            end_ms: end as i64,
        };
    }
    TimeRange::Last {
        count: number("count").map_or(1, |n| n.clamp(1.0, 100_000.0) as u32),
        unit: match text(value, "unit").as_str() {
            "months" => TimeUnit::Months,
            "weeks" => TimeUnit::Weeks,
            "days" => TimeUnit::Days,
            "minutes" => TimeUnit::Minutes,
            _ => TimeUnit::Hours,
        },
    }
}

fn value_type(name: &str) -> Option<ValueType> {
    Some(match name {
        "string" => ValueType::String,
        "int" | "int32" => ValueType::Int,
        "long" | "int64" => ValueType::Long,
        "real" | "float64" => ValueType::Real,
        "decimal" => ValueType::Decimal,
        "bool" => ValueType::Bool,
        "datetime" => ValueType::Datetime,
        _ => return None,
    })
}

/// The visual for a `visualType`, and whether it is the same one.
fn visual(name: &str, donut: bool) -> (Visual, bool) {
    let plain: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match plain.as_str() {
        "table" => (Visual::Table, true),
        "card" | "stat" => (Visual::Stat, true),
        "multistat" => (Visual::MultiStat, true),
        "markdowncard" | "markdown" => (Visual::Markdown, true),
        "timechart" => (Visual::TimeChart, true),
        "line" => (Visual::Line, true),
        "area" => (Visual::Area, true),
        "stackedarea" => (Visual::StackedArea, true),
        "column" => (Visual::Column, true),
        "stackedcolumn" => (Visual::StackedColumn, true),
        "bar" => (Visual::Bar, true),
        "stackedbar" => (Visual::StackedBar, true),
        "scatter" => (Visual::Scatter, true),
        "pie" if donut => (Visual::Donut, true),
        "pie" => (Visual::Pie, true),
        "heatmap" => (Visual::Heatmap, true),
        "funnel" => (Visual::Funnel, true),
        // The line is the data; the anomaly marks are not drawn.
        "anomalychart" | "anomaly" => (Visual::TimeChart, false),
        "stackedarea100" => (Visual::StackedArea, false),
        "stackedcolumn100" => (Visual::StackedColumn, false),
        "stackedbar100" => (Visual::StackedBar, false),
        _ => (Visual::Table, false),
    }
}

fn visual_name(visual: Visual) -> &'static str {
    match visual {
        Visual::Table => "table",
        Visual::Stat => "card",
        Visual::MultiStat => "multistat",
        Visual::Markdown => "markdownCard",
        Visual::TimeChart => "timechart",
        Visual::Line => "line",
        Visual::Area => "area",
        Visual::StackedArea => "stackedarea",
        Visual::Column => "column",
        Visual::StackedColumn => "stackedcolumn",
        Visual::Bar => "bar",
        Visual::StackedBar => "stackedbar",
        Visual::Scatter => "scatter",
        Visual::Pie | Visual::Donut => "pie",
        Visual::Heatmap => "heatmap",
        Visual::Funnel => "funnel",
    }
}

fn visual_options(options: &Value, at: &At, issues: &mut Issues) -> VisualOptions {
    let base = options
        .pointer("/multipleYAxes/base")
        .cloned()
        .unwrap_or(Value::Null);
    let number = |holder: &Value, key: &str| specified(holder.get(key)).and_then(Value::as_f64);
    let title = |holder: &Value, key: &str| Some(text(holder, key)).filter(|t| !t.is_empty());
    let mut series = columns(options, "seriesColumns");
    if series.len() > 1 {
        issues.add(at, What::ExtraSeries);
        series.truncate(1);
    }
    let mut y = columns(options, "yColumns");
    if y.is_empty() {
        y.extend(column(options, "yColumn"));
    }
    let mut lines: Vec<f64> = list(&base, "horizontalLines")
        .iter()
        .filter_map(|l| l.get("value").and_then(Value::as_f64))
        .collect();
    let old_line = text(options, "horizontalLine");
    match old_line.trim().parse::<f64>() {
        Ok(line) if line.is_finite() => lines.push(line),
        _ if !old_line.trim().is_empty() => issues.setting(at, "horizontalLine"),
        _ => {}
    }
    VisualOptions {
        x: column(options, "xColumn"),
        y,
        series: series.pop(),
        value: column(options, "multiStat__valueColumn")
            .or_else(|| column(options, "heatMap__dataColumn")),
        label: column(options, "multiStat__labelColumn"),
        x_title: title(options, "xColumnTitle"),
        y_title: title(&base, "label").or_else(|| title(options, "yColumnTitle")),
        y_min: number(&base, "yAxisMinimumValue").or_else(|| number(options, "yAxisMinimumValue")),
        y_max: number(&base, "yAxisMaximumValue").or_else(|| number(options, "yAxisMaximumValue")),
        lines,
        hide_legend: options.get("hideLegend").and_then(Value::as_bool) == Some(true),
    }
}

/// Settings read above; the rest are reported unless they hold what the web
/// UI writes when the user has set nothing.
fn unsupported_options(options: &Value, visual: Visual, at: &At, issues: &mut Issues) {
    const READ: &[&str] = &[
        "xColumn",
        "yColumn",
        "yColumns",
        "seriesColumns",
        "xColumnTitle",
        "yColumnTitle",
        "yAxisMinimumValue",
        "yAxisMaximumValue",
        "hideLegend",
        "hideTileTitle",
        "horizontalLine",
        "multiStat__valueColumn",
        "multiStat__labelColumn",
        "heatMap__dataColumn",
        "pie__kind",
        "crossFilter",
        "crossFilterDisabled",
        "colorRules",
        "colorRulesDisabled",
        "colorStyle",
        "drillthrough",
        "drillthroughDisabled",
        "multipleYAxes",
    ];
    for (key, value) in options.as_object().into_iter().flatten() {
        let elsewhere = match key.split_once("__").map(|(kind, _)| kind) {
            Some("map") => visual != Visual::Table,
            Some("heatMap") => visual != Visual::Heatmap,
            Some("pie") => !matches!(visual, Visual::Pie | Visual::Donut),
            Some("multiStat") => !matches!(visual, Visual::Stat | Visual::MultiStat),
            Some("table") => visual != Visual::Table,
            Some("line") => !matches!(visual, Visual::Line | Visual::TimeChart),
            _ => false,
        };
        if elsewhere
            || READ.contains(&key.as_str())
            || is_nothing(value)
            || is_untouched(key, value)
        {
            continue;
        }
        issues.setting(at, key);
    }
    let disabled = |key: &str| options.get(key).and_then(Value::as_bool) == Some(true);
    if !disabled("drillthroughDisabled") && !list(options, "drillthrough").is_empty() {
        issues.add(at, What::Drillthrough);
    }
    if let Some(axes) = options.get("multipleYAxes") {
        if !list(axes, "additional").is_empty() {
            issues.setting(at, "multipleYAxes.additional");
        }
        if axes.pointer("/base/yAxisScale").and_then(Value::as_str) == Some("log") {
            issues.setting(at, "multipleYAxes.base.yAxisScale");
        }
    }
}

fn is_untouched(key: &str, value: &Value) -> bool {
    match key {
        "xAxisScale" | "yAxisScale" => value == "linear",
        "legendLocation" => value == "bottom",
        "multiStat__textSize" => value == "auto",
        "multiStat__displayOrientation" => value == "horizontal",
        "selectedDataOnLoad" => *value == json!({"all": true, "limit": 10}),
        "dataPointsTooltip" => *value == json!({"all": false, "limit": 1}),
        "pie__label" => *value == json!(["name", "percentage"]),
        "pie__tooltip" => *value == json!(["name", "percentage", "value"]),
        "pie__orderBy" => value == "size",
        // The grid opens links in any cell already.
        "table__enableRenderLinks" => true,
        _ => false,
    }
}

fn rule_color(name: &str) -> Option<RuleColor> {
    Some(match name {
        "red" => RuleColor::Red,
        "yellow" => RuleColor::Yellow,
        "green" => RuleColor::Green,
        "blue" => RuleColor::Blue,
        _ => return None,
    })
}

fn color_name(color: RuleColor) -> &'static str {
    match color {
        RuleColor::Red => "red",
        RuleColor::Yellow => "yellow",
        RuleColor::Green => "green",
        RuleColor::Blue => "blue",
    }
}

fn color_rules(options: &Value, at: &At, issues: &mut Issues) -> Vec<ColorRule> {
    if options.get("colorRulesDisabled").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    list(options, "colorRules")
        .iter()
        .filter_map(|rule| color_rule(rule, at, issues))
        .collect()
}

fn color_rule(rule: &Value, at: &At, issues: &mut Issues) -> Option<ColorRule> {
    let mut part = |name: &str| issues.add(at, What::RulePart(name.to_string()));
    let rule_type = text(rule, "ruleType");
    if rule_type == "colorByValue" {
        let bound = |key: &str| {
            rule.get(key)
                .and_then(scalar)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite())
        };
        let theme = rule
            .get("themeName")
            .filter(|t| !t.is_null())
            .map(|t| serde_json::from_value::<Theme>(t.clone()));
        if matches!(theme, Some(Err(_))) {
            part("themeName");
        }
        if text(rule, "applyTo") == "rows" {
            part("applyTo rows");
        }
        let column = column(rule, "column");
        return Some(ColorRule {
            id: text(rule, "id"),
            name: text(rule, "ruleName"),
            apply: ApplyTo::Column(column.clone()),
            kind: RuleKind::Value {
                column,
                theme: theme.and_then(Result::ok).unwrap_or_default(),
                min: bound("minValue"),
                max: bound("maxValue"),
                reverse: rule.get("reverseTheme").and_then(Value::as_bool) == Some(true),
            },
        });
    }
    if !matches!(rule_type.as_str(), "" | "colorByCondition") {
        part(&rule_type);
        return None;
    }
    // The oldest files name one column for the whole rule and one `value`
    // per condition.
    let shared = column(rule, "column");
    let mut conditions = Vec::new();
    for item in list(rule, "conditions") {
        let operator = item.get("operator").cloned().unwrap_or(Value::Null);
        let Ok(op) = serde_json::from_value::<ConditionOp>(operator) else {
            // A rule missing a condition would match more than it should.
            part("operator");
            return None;
        };
        let mut values: Vec<String> = list(item, "values").iter().filter_map(scalar).collect();
        if values.is_empty() {
            values.extend(item.get("value").and_then(scalar));
        }
        conditions.push(Condition {
            column: column(item, "column").or_else(|| shared.clone()),
            op,
            values,
        });
    }
    if !text(rule, "icon").is_empty() || rule.pointer("/indicator/icon").is_some() {
        part("icon");
    }
    if rule.get("hideText").and_then(Value::as_bool) == Some(true) {
        part("hideText");
    }
    Some(ColorRule {
        id: text(rule, "id"),
        name: text(rule, "ruleName"),
        apply: if text(rule, "applyTo") == "rows" {
            ApplyTo::Row
        } else {
            ApplyTo::Column(column(rule, "applyToColumn").or(shared))
        },
        kind: RuleKind::Condition {
            any: text(rule, "chainingOperator") == "or",
            conditions,
            color: rule_color(&text(rule, "color")),
            bold: text(rule, "colorStyle") == "bold",
            tag: text(rule, "tag"),
        },
    })
}

/// Ids as the web UI wants them: a UUID each, the same one wherever it is
/// used.
#[derive(Default)]
struct Ids(BTreeMap<String, String>);

impl Ids {
    fn of(&mut self, id: &str) -> String {
        if Uuid::parse_str(id).is_ok() {
            return id.to_string();
        }
        self.0
            .entry(id.to_string())
            .or_insert_with(super::new_id)
            .clone()
    }
}

fn is_adx_variable(name: &str) -> bool {
    !name.trim().is_empty()
        && !name.starts_with("__")
        && !name.ends_with("__")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
}

/// Names must have a character and no line break.
fn one_line(name: &str, otherwise: &str) -> String {
    let line = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        otherwise.to_string()
    } else {
        line
    }
}

/// Write `dashboard` for the web UI. `cluster` and `database` are those of
/// the open connection, for tiles that run on it.
pub fn export(dashboard: &Dashboard, cluster: &str, database: &str) -> Exported {
    let mut writer = Writer {
        dashboard,
        ids: Ids::default(),
        queries: Vec::new(),
        issues: Issues::default(),
        connection: super::new_id(),
    };
    let mut sources = vec![json!({
        "id": writer.connection,
        "kind": "manual-kusto",
        "name": one_line(database, "Database"),
        "clusterUri": without_credentials(cluster),
        "database": database,
    })];
    for source in &dashboard.sources {
        sources.push(json!({
            "id": writer.ids.of(&source.id),
            "kind": "manual-kusto",
            "name": one_line(&source.name, "Data source"),
            "clusterUri": source.cluster.as_deref().map_or_else(
                || without_credentials(cluster),
                without_credentials,
            ),
            "database": source.database.as_deref().unwrap_or(database),
        }));
    }
    let base_queries: Vec<Value> = dashboard
        .base_queries
        .iter()
        .map(|base| {
            writer.check_variable(&At::Dashboard, &base.variable);
            // The file format gives a base query a data source of its own:
            // the one of the tiles that read it.
            let source = dashboard
                .tiles
                .iter()
                .find(|t| t.visual.has_query() && uses_variable(&t.text, &base.variable))
                .map(|t| t.source.clone())
                .unwrap_or_default();
            let query = writer.query(&base.query, &source);
            json!({
                "id": writer.ids.of(&base.id),
                "queryId": query,
                "variableName": base.variable,
            })
        })
        .collect();
    let pages: Vec<Value> = dashboard
        .pages
        .iter()
        .enumerate()
        .map(|(i, page)| {
            json!({
                "id": writer.ids.of(&page.id),
                "name": one_line(&page.name, &format!("Page {}", i + 1)),
            })
        })
        .collect();
    let parameters: Vec<Value> = dashboard
        .parameters
        .iter()
        .map(|p| writer.parameter(p))
        .collect();
    let tiles: Vec<Value> = dashboard.tiles.iter().map(|t| writer.tile(t)).collect();
    let mut root = json!({
        "$schema": format!(
            "https://dataexplorer.azure.com/static/d/schema/{EXPORT_VERSION}/dashboard.json"
        ),
        "schema_version": EXPORT_VERSION,
        "id": writer.ids.of(&dashboard.id),
        "title": one_line(&dashboard.title, "Dashboard"),
        "autoRefresh": { "enabled": dashboard.refresh.enabled },
        "baseQueries": base_queries,
        "dataSources": sources,
        "pages": pages,
        "tiles": tiles,
        "parameters": parameters,
        "queries": writer.queries,
    });
    if let Some(every) = dashboard.refresh.interval() {
        root["autoRefresh"]["defaultInterval"] = json!(interval_name(every));
        root["autoRefresh"]["minInterval"] = json!(interval_name(
            dashboard.refresh.min_secs.max(REFRESH_FLOOR_SECS)
        ));
    }
    Exported {
        json: serde_json::to_string_pretty(&root).unwrap_or_default(),
        issues: writer.issues.0.into_iter().collect(),
    }
}

/// The schema's shortest interval that is at least `secs`.
fn interval_name(secs: u64) -> &'static str {
    match secs {
        0..=30 => "30s",
        31..=60 => "1m",
        61..=300 => "5m",
        301..=900 => "15m",
        901..=1_800 => "30m",
        1_801..=3_600 => "1h",
        3_601..=7_200 => "2h",
        _ => "1d",
    }
}

struct Writer<'d> {
    dashboard: &'d Dashboard,
    ids: Ids,
    queries: Vec<Value>,
    issues: Issues,
    /// The data source standing for the open connection.
    connection: String,
}

impl Writer<'_> {
    fn check_variable(&mut self, at: &At, name: &str) {
        if !is_adx_variable(name) {
            self.issues.add(at, What::Variable(name.to_string()));
        }
    }

    fn query(&mut self, body: &str, source: &SourceRef) -> String {
        let id = super::new_id();
        let source = match source {
            SourceRef::Connection => {
                json!({ "kind": "inline", "dataSourceId": self.connection })
            }
            SourceRef::Source { id } => {
                json!({ "kind": "inline", "dataSourceId": self.ids.of(id) })
            }
            SourceRef::Parameter { id } => {
                json!({ "kind": "parameter", "parameterId": self.ids.of(id) })
            }
        };
        let used: BTreeSet<&str> = self
            .dashboard
            .parameters
            .iter()
            .flat_map(Parameter::variables)
            .chain(
                self.dashboard
                    .base_queries
                    .iter()
                    .map(|b| b.variable.as_str()),
            )
            .filter(|v| uses_variable(body, v))
            .collect();
        self.queries.push(json!({
            "id": id,
            "dataSource": source,
            "usedVariables": used,
            "text": body,
        }));
        id
    }

    fn parameter(&mut self, parameter: &Parameter) -> Value {
        let at = At::Parameter(parameter.label.clone());
        for variable in parameter.variables() {
            self.check_variable(&at, variable);
        }
        let mut out = Map::new();
        out.insert("id".into(), json!(self.ids.of(&parameter.id)));
        out.insert(
            "displayName".into(),
            json!(one_line(&parameter.label, "Parameter")),
        );
        out.insert("description".into(), json!(parameter.description));
        out.insert(
            "showOnPages".into(),
            match &parameter.pages {
                None => json!({ "kind": "all" }),
                Some(pages) => {
                    let pages: Vec<String> = pages.iter().map(|p| self.ids.of(p)).collect();
                    json!({ "kind": "selection", "pageIds": pages })
                }
            },
        );
        let mut set = |key: &str, value: Value| {
            out.insert(key.to_string(), value);
        };
        match &parameter.kind {
            ParamKind::TimeRange {
                begin,
                end,
                default,
            } => {
                set("kind", json!("duration"));
                set("beginVariableName", json!(begin));
                set("endVariableName", json!(end));
                set(
                    "defaultValue",
                    match default {
                        TimeRange::Fixed { start_ms, end_ms } => {
                            json!({ "kind": "fixed", "start": start_ms, "end": end_ms })
                        }
                        TimeRange::Last { count, unit } => json!({
                            "kind": "dynamic",
                            "count": count,
                            "unit": match unit {
                                TimeUnit::Minutes => "minutes",
                                TimeUnit::Hours => "hours",
                                TimeUnit::Days => "days",
                                TimeUnit::Weeks => "weeks",
                                TimeUnit::Months => "months",
                            },
                        }),
                    },
                );
            }
            ParamKind::FreeText {
                variable,
                value_type,
                default,
            } => {
                set("kind", json!(value_type.keyword()));
                set("selectionType", json!("freetext"));
                set("variableName", json!(variable));
                set(
                    "defaultValue",
                    if default.is_empty() {
                        json!({ "kind": "all" })
                    } else {
                        json!({ "kind": "value", "value": default })
                    },
                );
            }
            ParamKind::Select {
                variable,
                value_type,
                multi,
                include_all,
                all_is_null,
                choices,
                default,
            } => {
                set("kind", json!(value_type.keyword()));
                set(
                    "selectionType",
                    json!(if *multi { "array" } else { "scalar" }),
                );
                set("variableName", json!(variable));
                set("includeAllOption", json!(include_all));
                if *multi {
                    set("allIsNull", json!(all_is_null));
                }
                set(
                    "defaultValue",
                    match default {
                        Selection::None => json!({ "kind": "no-selection" }),
                        Selection::All => json!({ "kind": "all" }),
                        Selection::First => json!({ "kind": "query-result" }),
                        Selection::Values(values) if *multi => {
                            json!({ "kind": "values", "values": values })
                        }
                        Selection::Values(values) => match values.first() {
                            Some(value) => json!({ "kind": "value", "value": value }),
                            None => json!({ "kind": "no-selection" }),
                        },
                    },
                );
                let list = match choices {
                    Choices::Fixed { values } => json!({
                        "kind": "static",
                        "values": values
                            .iter()
                            .map(|c| json!({ "value": c.value, "displayText": c.label() }))
                            .collect::<Vec<_>>(),
                    }),
                    Choices::Query {
                        query,
                        source,
                        value_column,
                        label_column,
                    } => {
                        let id = self.query(query, source);
                        let mut columns = Map::new();
                        for (key, column) in [("value", value_column), ("label", label_column)] {
                            if let Some(column) = column {
                                columns.insert(key.to_string(), json!(column));
                            }
                        }
                        json!({
                            "kind": "query",
                            "queryRef": { "kind": "query", "queryId": id },
                            "columns": columns,
                        })
                    }
                };
                set("dataSource", list);
            }
            ParamKind::DataSource { default } => {
                set("kind", json!("dataSource"));
                set(
                    "dataSource",
                    json!({ "kind": "dataSource", "values": { "kind": "all" } }),
                );
                let id = self.ids.of(default);
                set(
                    "defaultValue",
                    json!({ "kind": "dataSource", "dataSourceId": id }),
                );
            }
        }
        Value::Object(out)
    }

    fn tile(&mut self, tile: &Tile) -> Value {
        let at = At::Tile(tile.title.clone());
        if tile.alert.is_some() {
            self.issues.add(&at, What::Alert);
        }
        let mut out = json!({
            "id": self.ids.of(&tile.id),
            "title": tile.title,
            "hideTitle": tile.hide_title,
            "description": tile.description,
            "pageId": self.ids.of(&tile.page),
            "visualType": visual_name(tile.visual),
            "layout": {
                "x": tile.place.x,
                "y": tile.place.y,
                "width": tile.place.width.max(2),
                "height": tile.place.height,
            },
        });
        if tile.visual == Visual::Markdown {
            out["markdownText"] = json!(tile.text);
            out["visualOptions"] = json!({});
            return out;
        }
        let query = self.query(&tile.text, &tile.source);
        out["queryRef"] = json!({ "kind": "query", "queryId": query });
        out["visualOptions"] = self.options(tile);
        out
    }

    fn options(&mut self, tile: &Tile) -> Value {
        let options = &tile.options;
        let cross: Vec<Value> = tile
            .cross_filters
            .iter()
            .map(|c| {
                json!({
                    "interaction": "column",
                    "property": c.column,
                    "parameterId": self.ids.of(&c.parameter),
                    "disabled": false,
                })
            })
            .collect();
        let rules: Vec<Value> = tile
            .color_rules
            .iter()
            .map(|rule| {
                let id = self.ids.of(&rule.id);
                rule_json(rule, id, visual_name(tile.visual))
            })
            .collect();
        let mut out = json!({
            "crossFilter": cross,
            "crossFilterDisabled": tile.cross_filters.is_empty(),
            "colorRules": rules,
            "colorRulesDisabled": tile.color_rules.is_empty(),
        });
        match tile.visual {
            Visual::Stat | Visual::MultiStat => {
                out["multiStat__valueColumn"] = json!(options.value);
                if tile.visual == Visual::MultiStat {
                    out["multiStat__labelColumn"] = json!(options.label);
                }
            }
            visual if visual.is_chart() => {
                out["xColumn"] = json!(options.x);
                out["yColumns"] = json!((!options.y.is_empty()).then_some(&options.y));
                out["seriesColumns"] = json!(options.series.as_ref().map(|s| [s]));
                out["hideLegend"] = json!(options.hide_legend);
                out["xColumnTitle"] = json!(options.x_title.as_deref().unwrap_or_default());
                let lines: Vec<Value> = options
                    .lines
                    .iter()
                    .map(|value| json!({ "id": super::new_id(), "value": value }))
                    .collect();
                out["multipleYAxes"] = json!({
                    "base": {
                        "id": "-1",
                        "columns": [],
                        "label": options.y_title.as_deref().unwrap_or_default(),
                        "yAxisMinimumValue": options.y_min,
                        "yAxisMaximumValue": options.y_max,
                        "yAxisScale": "linear",
                        "horizontalLines": lines,
                    },
                    "additional": [],
                    "showMultiplePanels": false,
                });
                if matches!(visual, Visual::Pie | Visual::Donut) {
                    let kind = if visual == Visual::Donut {
                        "donut"
                    } else {
                        "pie"
                    };
                    out["pie__kind"] = json!(kind);
                }
                if visual == Visual::Heatmap {
                    out["heatMap__dataColumn"] = json!(options.value);
                }
            }
            _ => {}
        }
        out
    }
}

fn rule_json(rule: &ColorRule, id: String, visual: &str) -> Value {
    let (apply, apply_column) = match &rule.apply {
        ApplyTo::Row => ("rows", None),
        ApplyTo::Column(column) => ("cells", column.clone()),
    };
    match &rule.kind {
        RuleKind::Value {
            column,
            theme,
            min,
            max,
            reverse,
        } => json!({
            "id": id,
            "ruleName": rule.name,
            "ruleType": "colorByValue",
            "applyTo": apply,
            "visualType": visual,
            "column": column,
            "themeName": theme,
            "minValue": min.map(|v| v.to_string()),
            "maxValue": max.map(|v| v.to_string()),
            "reverseTheme": reverse,
        }),
        RuleKind::Condition {
            any,
            conditions,
            color,
            bold,
            tag,
        } => json!({
            "id": id,
            "ruleName": rule.name,
            "ruleType": "colorByCondition",
            "applyTo": apply,
            "visualType": visual,
            "applyToColumn": apply_column,
            "chainingOperator": if *any { "or" } else { "and" },
            "colorStyle": if *bold { "bold" } else { "light" },
            "color": color.map(color_name),
            "tag": tag,
            "icon": null,
            "hideText": false,
            "conditions": conditions
                .iter()
                .map(|c| json!({
                    "column": c.column,
                    "operator": c.op.symbol(),
                    "values": c.values,
                }))
                .collect::<Vec<_>>(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "0c1f3a52-0a39-4a5b-8f0e-000000000001";
    const SOURCE: &str = "0c1f3a52-0a39-4a5b-8f0e-000000000002";
    const STATE: &str = "0c1f3a52-0a39-4a5b-8f0e-000000000003";

    fn new_file() -> Value {
        json!({
            "schema_version": "60",
            "id": "0c1f3a52-0a39-4a5b-8f0e-000000000000",
            "title": "Storms",
            "autoRefresh": { "enabled": true, "defaultInterval": "10s", "minInterval": "1s" },
            "changeDetection": { "kind": "liveUpdates" },
            "pages": [{ "id": PAGE, "name": "One" }],
            "dataSources": [{
                "id": SOURCE, "kind": "manual-kusto", "name": "Samples",
                "clusterUri": "https://help.kusto.windows.net", "database": "Samples"
            }],
            "baseQueries": [{ "id": "b1", "queryId": "q2", "variableName": "_storms" }],
            "queries": [
                { "id": "q1", "text": "_storms | where State in (_state)",
                  "dataSource": { "kind": "inline", "dataSourceId": SOURCE }, "usedVariables": [] },
                { "id": "q2", "text": "StormEvents",
                  "dataSource": { "kind": "inline", "dataSourceId": SOURCE }, "usedVariables": [] },
                { "id": "q3", "text": "StormEvents | distinct State",
                  "dataSource": { "kind": "inline", "dataSourceId": SOURCE }, "usedVariables": [] }
            ],
            "parameters": [
                { "kind": "duration", "id": "t", "displayName": "Time", "description": "",
                  "beginVariableName": "_startTime", "endVariableName": "_endTime",
                  "defaultValue": { "kind": "dynamic", "count": 7, "unit": "days" },
                  "showOnPages": { "kind": "all" } },
                { "kind": "string", "id": STATE, "displayName": "State", "description": "",
                  "variableName": "_state", "selectionType": "array", "includeAllOption": true,
                  "defaultValue": { "kind": "all" },
                  "showOnPages": { "kind": "selection", "pageIds": [PAGE] },
                  "dataSource": { "kind": "query", "columns": { "value": "State" },
                                  "queryRef": { "kind": "query", "queryId": "q3" } } }
            ],
            "tiles": [
                { "id": "t1", "title": "By state", "pageId": PAGE, "visualType": "column",
                  "layout": { "x": 0, "y": 0, "width": 9, "height": 7 },
                  "queryRef": { "kind": "query", "queryId": "q1" },
                  "visualOptions": {
                      "xColumn": "State", "yColumns": ["Count"], "seriesColumns": null,
                      "xAxisScale": "log", "yAxisScale": "linear", "map__type": "bubble",
                      "multipleYAxes": { "base": { "label": "Storms", "yAxisMinimumValue": 0,
                          "yAxisScale": "linear", "horizontalLines": [{ "id": "h", "value": 5 }] },
                          "additional": [{}] },
                      "drillthrough": [{ "pairs": [] }],
                      "crossFilter": [{ "interaction": "column", "property": "State",
                                        "parameterId": STATE, "disabled": false }]
                  } },
                { "id": "t2", "title": "Where", "pageId": PAGE, "visualType": "map",
                  "layout": { "x": 9, "y": 0, "width": 9, "height": 7 },
                  "queryRef": { "kind": "baseQuery", "baseQueryId": "b1" },
                  "visualOptions": { "map__type": "bubble" }, "insightPrompt": "why" },
                { "id": "t3", "title": "Note", "pageId": PAGE, "visualType": "markdownCard",
                  "layout": { "x": 0, "y": 7, "width": 9, "height": 2 },
                  "markdownText": "# Hi", "visualOptions": {} }
            ]
        })
    }

    #[test]
    fn a_file_opens_with_every_unused_part_named() {
        let Imported { dashboard, issues } = import(&new_file().to_string()).unwrap();
        assert_eq!(dashboard.tiles.len(), 3);
        let chart = &dashboard.tiles[0];
        assert_eq!(chart.visual, Visual::Column);
        assert_eq!(chart.options.lines, [5.0]);
        assert_eq!(chart.options.y_title.as_deref(), Some("Storms"));
        assert_eq!(chart.cross_filters[0].parameter, STATE);
        assert_eq!(dashboard.tiles[1].text, "['_storms']");
        assert_eq!(dashboard.tiles[2].text, "# Hi");
        assert_eq!(dashboard.refresh.interval(), Some(REFRESH_FLOOR_SECS));
        let ParamKind::Select {
            multi, all_is_null, ..
        } = &dashboard.parameters[1].kind
        else {
            panic!("a list");
        };
        assert!(*multi && !*all_is_null);
        let has = |what: What| issues.iter().any(|i| i.what == what);
        for name in [
            "xAxisScale",
            "map__type",
            "insightPrompt",
            "multipleYAxes.additional",
        ] {
            assert!(has(What::Setting(name.into())), "{name}: {issues:?}");
        }
        assert!(has(What::LiveUpdates));
        assert!(has(What::Drillthrough));
        assert!(has(What::RefreshRaised("10s".into())));
        assert!(has(What::Visual {
            name: "map".into(),
            shown: "table",
        }));
        assert!(!has(What::Setting("yAxisScale".into())));
        assert_eq!(
            issues
                .iter()
                .filter(|i| i.what == What::Setting("map__type".into()))
                .count(),
            1,
            "a map setting on a column chart says nothing"
        );
    }

    #[test]
    fn an_old_file_opens_too() {
        let file = json!({
            "schema_version": "20",
            "title": "Old",
            "pages": [{ "id": PAGE, "name": "One" }],
            "dataSources": [{ "id": SOURCE, "name": "AI", "scopeId": "kusto",
                              "kind": "app-insights", "application": "a" }],
            "parameters": [{
                "kind": "int64", "id": "p", "displayName": "N", "variableName": "n",
                "selectionType": "single-all", "defaultValue": { "kind": "value", "value": 5 },
                "dataSource": { "kind": "query", "consumedVariables": [], "query": "T",
                                "dataSourceId": SOURCE, "columns": { "value": "x" } }
            }],
            "tiles": [{
                "id": "t", "title": "A", "query": "T | take n", "pageId": PAGE,
                "layout": { "x": 0, "y": 0, "width": 4, "height": 6 }, "visualType": "area",
                "dataSourceId": SOURCE, "usedParamVariables": ["n"],
                "visualOptions": {
                    "xColumn": { "type": "specified", "value": "t" },
                    "yColumns": { "type": "infer" },
                    "colorRules": [{ "id": "r", "column": { "type": "specified", "value": "c" },
                        "conditions": [{ "operator": ">", "value": "3" }], "color": "red",
                        "indicator": { "kind": "none" } }]
                }
            }]
        });
        let Imported { dashboard, issues } = import(&file.to_string()).unwrap();
        let tile = &dashboard.tiles[0];
        assert_eq!(tile.text, "T | take n");
        assert_eq!(tile.options.x.as_deref(), Some("t"));
        assert!(tile.options.y.is_empty());
        assert_eq!(tile.color_rules.len(), 1);
        assert!(matches!(
            &dashboard.parameters[0].kind,
            ParamKind::Select { value_type: ValueType::Long, include_all: true,
                all_is_null: true, default: Selection::Values(v), .. } if v == &["5"]
        ));
        assert!(
            issues
                .iter()
                .any(|i| i.what == What::Kind("app-insights".into()))
        );
        // Its queries must not run on whatever cluster happens to be open.
        assert_eq!(dashboard.sources[0].cluster.as_deref(), Some(""));
    }

    #[test]
    fn what_was_imported_exports_and_imports_the_same() {
        let first = import(&new_file().to_string()).unwrap().dashboard;
        let out = export(&first, "https://c.kusto.windows.net", "db");
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        let second = import(&out.json).unwrap();
        assert_eq!(second.issues, []);
        let second = second.dashboard;
        assert_eq!(second.title, first.title);
        assert_eq!(second.tiles.len(), first.tiles.len());
        for (a, b) in first.tiles.iter().zip(&second.tiles) {
            assert_eq!(a.text, b.text);
            assert_eq!(a.place, b.place);
            assert_eq!(a.options, b.options);
            assert_eq!(a.cross_filters, b.cross_filters);
        }
        assert!(matches!(
            second.parameters[1].kind,
            ParamKind::Select { .. }
        ));
        assert_eq!(second.refresh, first.refresh);
    }

    #[test]
    fn a_broken_or_hostile_file_is_an_error_or_a_report() {
        assert!(matches!(import("{"), Err(OpenError::Json(_))));
        assert_eq!(import("[]"), Err(OpenError::NotADashboard));
        let mut file = new_file();
        file["schema_version"] = json!(999);
        file["tiles"][0]["queryRef"]["queryId"] = json!("nowhere");
        file["tiles"][0]["layout"]["x"] = json!(-4);
        file["dataSources"][0]["clusterUri"] = json!("https://me:secret@help.kusto.windows.net");
        file["parameters"][0]["kind"] = json!("guess");
        let Imported { dashboard, issues } = import(&file.to_string()).unwrap();
        let has = |what: What| issues.iter().any(|i| i.what == what);
        assert!(has(What::NewerSchema("999".into())));
        assert!(has(What::Missing("query")));
        assert!(has(What::Kind("guess".into())));
        assert!(!dashboard.to_json().contains("secret"));
    }

    #[test]
    fn a_rule_that_cannot_be_read_whole_is_left_out() {
        let rule = json!({ "id": "r", "ruleName": "n", "ruleType": "colorByCondition",
            "applyTo": "rows", "chainingOperator": "and", "color": "red",
            "conditions": [{ "column": "a", "operator": ">", "values": ["1"] },
                           { "column": "b", "operator": "has", "values": ["x"] }] });
        let mut issues = Issues::default();
        assert!(color_rule(&rule, &At::Dashboard, &mut issues).is_none());
        assert_eq!(issues.0.len(), 1);
    }
}
