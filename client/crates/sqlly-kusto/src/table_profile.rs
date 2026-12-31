//! What is in a table and how much room it takes: its size, its columns'
//! values, and how large it is likely to grow.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use crate::RawTable;
use crate::schema_script::{Column, timespan_seconds};
use crate::text::entity;

const SECONDS_PER_DAY: f64 = 86_400.0;

pub fn details_command(table: &str) -> String {
    format!(".show table {} details", entity(table))
}

/// Size per column. The service reads one percent of the hot cache unless
/// told otherwise.
pub fn statistics_command(table: &str, percent: u8, include_cold: bool) -> String {
    format!(
        ".show table {} data statistics with (samplepercent = {}, scope = \"{}\")",
        entity(table),
        percent.clamp(1, 100),
        if include_cold { "all" } else { "hotcache" }
    )
}

pub fn columns_command(table: &str) -> String {
    format!(".show table {} cslschema | project Schema", entity(table))
}

/// The columns in [`columns_command`]'s one row: `a:string,['b c']:long`.
pub fn parse_columns(table: &RawTable) -> Option<Vec<Column>> {
    let text = table.text(0, &["Schema"])?;
    let mut schema = crate::schema_script::Schema::default();
    schema.read_script(&format!(".create table T ({text})"));
    schema
        .objects
        .into_values()
        .find_map(|definition| match definition {
            crate::schema_script::Definition::Table(table) => Some(table.columns),
            _ => None,
        })
}

/// `.show table … details`. `None` in a field the service did not report.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableDetails {
    pub rows: Option<i64>,
    pub extents: Option<i64>,
    pub original_bytes: Option<f64>,
    /// Compressed data and index together.
    pub stored_bytes: Option<f64>,
    pub hot_rows: Option<i64>,
    pub hot_original_bytes: Option<f64>,
    pub hot_stored_bytes: Option<f64>,
    /// The effective policies, also when the table takes the database's.
    pub retention_days: Option<f64>,
    pub hot_days: Option<f64>,
    pub oldest: Option<DateTime<Utc>>,
    pub newest: Option<DateTime<Utc>>,
    pub folder: String,
    pub docstring: String,
}

pub fn parse_details(table: &RawTable) -> Option<TableDetails> {
    if table.rows.is_empty() {
        return None;
    }
    let days = |policy: &[&str], fields: &[&str]| -> Option<f64> {
        let policy = table.json(0, policy)?;
        let span = fields
            .iter()
            .find_map(|field| policy.get(field).and_then(span_text))?;
        Some(timespan_seconds(&span)? / SECONDS_PER_DAY)
    };
    Some(TableDetails {
        rows: table.integer(0, &["TotalRowCount"]),
        extents: table.integer(0, &["TotalExtents"]),
        original_bytes: table.number(0, &["TotalOriginalSize"]),
        stored_bytes: table.number(0, &["TotalExtentSize"]),
        hot_rows: table.integer(0, &["HotRowCount"]),
        hot_original_bytes: table.number(0, &["HotOriginalSize"]),
        hot_stored_bytes: table.number(0, &["HotExtentSize"]),
        retention_days: days(&["RetentionPolicy"], &["SoftDeletePeriod"]),
        hot_days: days(&["CachingPolicy"], &["DataHotSpan", "HotSpan"]),
        oldest: table.time(0, &["MinExtentsCreationTime"]),
        newest: table.time(0, &["MaxExtentsCreationTime"]),
        folder: table.text(0, &["Folder"]).unwrap_or_default(),
        docstring: table.text(0, &["DocString"]).unwrap_or_default(),
    })
}

/// A timespan in a policy: plain text, or `{"Value": "…"}` in the caching
/// policy.
fn span_text(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .or_else(|| value.get("Value")?.as_str())
        .map(str::to_string)
}

/// How many times smaller the stored data is than what was ingested.
pub fn compression(original_bytes: Option<f64>, stored_bytes: Option<f64>) -> Option<f64> {
    let (original, stored) = (original_bytes?, stored_bytes?);
    (original > 0.0 && stored > 0.0).then_some(original / stored)
}

// ---- column values -----------------------------------------------------------

/// How much of the table the column profile reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    /// About this many rows, picked by the service.
    Rows(u32),
    WholeTable,
}

/// Values listed per column.
const TOP_VALUES: usize = 5;
/// Columns per query, so a wide table does not become one huge query.
const COLUMNS_PER_QUERY: usize = 20;
/// Characters of one value the query returns.
const VALUE_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Text,
    /// Has a least and a greatest value.
    Ordered,
    /// Only counted.
    Plain,
}

fn shape(data_type: &str) -> Shape {
    match data_type {
        "string" => Shape::Text,
        "int" | "long" | "real" | "decimal" | "datetime" | "timespan" => Shape::Ordered,
        _ => Shape::Plain,
    }
}

/// One query for each [`COLUMNS_PER_QUERY`] columns. Every query returns one
/// row a column, with the column's position in `Ordinal`.
pub fn profile_queries(table: &str, columns: &[Column], sample: Sample) -> Vec<String> {
    let numbered: Vec<(usize, &Column)> = columns.iter().enumerate().collect();
    numbered
        .chunks(COLUMNS_PER_QUERY)
        .map(|chunk| {
            let source = entity(table);
            let renamed: Vec<String> = chunk
                .iter()
                .map(|(i, c)| format!("c{i} = {}", entity(&c.name)))
                .collect();
            let rows = match sample {
                Sample::Rows(n) => format!(
                    "materialize({source} | sample {n} | project {})",
                    renamed.join(", ")
                ),
                Sample::WholeTable => format!("{source} | project {}", renamed.join(", ")),
            };
            let legs: Vec<String> = chunk
                .iter()
                .map(|(i, column)| column_leg(*i, &column.data_type))
                .collect();
            format!("let s = {rows};\nunion\n{}", legs.join(",\n"))
        })
        .collect()
}

fn column_leg(i: usize, data_type: &str) -> String {
    let shape = shape(data_type);
    let missing = if shape == Shape::Text {
        format!("isempty(c{i})")
    } else {
        format!("isnull(c{i})")
    };
    // A dynamic value can only be counted as text.
    let value = if data_type == "dynamic" {
        format!("tostring(c{i})")
    } else {
        format!("c{i}")
    };
    let (min, max) = match shape {
        // One NaN would make both ends NaN.
        Shape::Ordered if data_type == "real" => (
            format!("tostring(minif(c{i}, not(isnan(c{i}))))"),
            format!("tostring(maxif(c{i}, not(isnan(c{i}))))"),
        ),
        Shape::Ordered => (
            format!("tostring(min(c{i}))"),
            format!("tostring(max(c{i}))"),
        ),
        _ => ("''".to_string(), "''".to_string()),
    };
    let (shortest, longest) = match shape {
        Shape::Text => (
            format!("minif(strlen(c{i}), isnotempty(c{i}))"),
            format!("max(strlen(c{i}))"),
        ),
        _ => ("long(null)".to_string(), "long(null)".to_string()),
    };
    // Constants are not aggregates, so they are added after the summary.
    let mut aggregates = vec![
        "Rows = count()".to_string(),
        format!("Missing = countif({missing})"),
        format!("Distinct = dcountif({value}, not({missing}))"),
    ];
    let mut constants = vec![format!("Ordinal = {i}")];
    for (name, expression) in [
        ("Min", min),
        ("Max", max),
        ("Shortest", shortest),
        ("Longest", longest),
    ] {
        let assignment = format!("{name} = {expression}");
        if expression.starts_with("''") || expression.starts_with("long(null)") {
            constants.push(assignment);
        } else {
            aggregates.push(assignment);
        }
    }
    constants.push(format!(
        "Top = tostring(toscalar(s | where not({missing}) | summarize n = count() by v = substring(tostring(c{i}), 0, {VALUE_CHARS}) | top {TOP_VALUES} by n desc | summarize make_list(bag_pack('v', v, 'n', n))))"
    ));
    format!(
        "(s | summarize {} | extend {})",
        aggregates.join(", "),
        constants.join(", ")
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnProfile {
    pub name: String,
    pub data_type: String,
    /// Rows read, not rows in the table.
    pub rows: i64,
    /// Null, or an empty string.
    pub missing: i64,
    /// Kusto's `dcount` is itself an estimate.
    pub distinct: i64,
    pub min: Option<String>,
    pub max: Option<String>,
    pub shortest: Option<i64>,
    pub longest: Option<i64>,
    /// Most frequent first; a long value is cut.
    pub top: Vec<(String, i64)>,
}

/// The profiles in the results of [`profile_queries`], by column position.
/// A column the results do not hold is absent, not empty.
pub fn parse_profile(table: &RawTable, columns: &[Column]) -> BTreeMap<usize, ColumnProfile> {
    let mut out = BTreeMap::new();
    for row in 0..table.rows.len() {
        let Some(i) = table
            .integer(row, &["Ordinal"])
            .and_then(|i| usize::try_from(i).ok())
        else {
            continue;
        };
        let (Some(column), Some(rows), Some(missing), Some(distinct)) = (
            columns.get(i),
            table.integer(row, &["Rows"]),
            table.integer(row, &["Missing"]),
            table.integer(row, &["Distinct"]),
        ) else {
            continue;
        };
        let mut top: Vec<(String, i64)> = table
            .json(row, &["Top"])
            .and_then(|json| {
                json.as_array()?
                    .iter()
                    .map(|entry| {
                        Some((
                            entry.get("v")?.as_str()?.to_string(),
                            entry.get("n")?.as_i64()?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.insert(
            i,
            ColumnProfile {
                name: column.name.clone(),
                data_type: column.data_type.clone(),
                rows,
                missing,
                // An estimate, which can come out above the values read.
                distinct: distinct.min((rows - missing).max(0)),
                min: table.text(row, &["Min"]),
                max: table.text(row, &["Max"]),
                shortest: table.integer(row, &["Shortest"]),
                longest: table.integer(row, &["Longest"]),
                top,
            },
        );
    }
    out
}

// ---- size forecast -----------------------------------------------------------

/// Days of ingestion the volume is measured over.
pub const VOLUME_DAYS: u32 = 30;

/// Data that arrived lately, from the extents themselves.
pub fn volume_command(table: &str) -> String {
    format!(
        ".show table {} extents | where MaxCreatedOn > ago({VOLUME_DAYS}d) | summarize Original = sum(OriginalSize), Stored = sum(ExtentSize), Days = (now() - min(MinCreatedOn)) / 1d",
        entity(table)
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Volume {
    pub original_bytes_per_day: f64,
    pub stored_bytes_per_day: f64,
    /// The span it was measured over.
    pub days: f64,
}

/// `None` when nothing arrived lately, or for less than a day: too little to
/// say what a day brings.
pub fn parse_volume(table: &RawTable) -> Option<Volume> {
    let days = table.number(0, &["Days"]).filter(|d| *d >= 1.0)?;
    let original = table.number(0, &["Original"]).filter(|b| *b > 0.0)?;
    let stored = table.number(0, &["Stored"]).filter(|b| *b > 0.0)?;
    Some(Volume {
        original_bytes_per_day: original / days,
        stored_bytes_per_day: stored / days,
        days,
    })
}

/// What [`forecast_size`] works from. Show these next to its answer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SizeInput {
    /// Uncompressed data ingested a day.
    pub original_bytes_per_day: f64,
    /// Uncompressed size over stored size.
    pub compression: f64,
    /// `None`: data is never deleted.
    pub retention_days: Option<f64>,
    /// `None`: all data stays in the hot cache.
    pub hot_days: Option<f64>,
    /// Stored now.
    pub current_bytes: f64,
    /// Age of the oldest data. Existing data is taken as spread evenly over
    /// it.
    pub current_age_days: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SizeForecast {
    pub stored_bytes_per_day: f64,
    /// Days from now, and stored bytes then.
    pub points: Vec<(u32, f64)>,
    /// Stored size once as much is deleted as arrives, and the part of it in
    /// the hot cache. `None` when data is never deleted.
    pub steady_bytes: Option<f64>,
    pub steady_hot_bytes: Option<f64>,
}

/// An estimate that assumes tomorrow's ingestion, compression and policies
/// are today's. `None` when an input makes no sense.
pub fn forecast_size(input: &SizeInput, at_days: &[u32]) -> Option<SizeForecast> {
    let usable = |n: f64| n.is_finite() && n >= 0.0;
    let ok = usable(input.original_bytes_per_day)
        && usable(input.current_bytes)
        && input.compression.is_finite()
        && input.compression > 0.0
        && input.retention_days.is_none_or(usable)
        && input.hot_days.is_none_or(usable)
        && input.current_age_days.is_none_or(usable);
    if !ok {
        return None;
    }
    let per_day = input.original_bytes_per_day / input.compression;
    let points = at_days
        .iter()
        .map(|&day| {
            let t = f64::from(day);
            let size = match input.retention_days {
                None => input.current_bytes + per_day * t,
                Some(keep) => {
                    // Data of age `a` is gone once `a + t` passes `keep`.
                    let age = input.current_age_days.unwrap_or(keep);
                    let left = if t >= keep {
                        0.0
                    } else if age <= 0.0 {
                        1.0
                    } else {
                        ((keep - t) / age).min(1.0)
                    };
                    input.current_bytes * left + per_day * t.min(keep)
                }
            };
            (day, size)
        })
        .collect();
    Some(SizeForecast {
        stored_bytes_per_day: per_day,
        points,
        steady_bytes: input.retention_days.map(|keep| per_day * keep),
        steady_hot_bytes: match (input.hot_days, input.retention_days) {
            (Some(hot), Some(keep)) => Some(per_day * hot.min(keep)),
            (Some(hot), None) => Some(per_day * hot),
            (None, Some(keep)) => Some(per_day * keep),
            (None, None) => None,
        },
    })
}

/// A retention or hot period this long means "keep everything": Kusto's own
/// default is 1,000 years.
pub fn limit_days(days: Option<f64>) -> Option<f64> {
    days.filter(|d| *d < 36_500.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str) -> Column {
        Column {
            name: name.to_string(),
            data_type: data_type.to_string(),
            docstring: String::new(),
        }
    }

    #[test]
    fn details_read_by_name_and_tell_absent_from_zero() {
        let table = RawTable::from_text(
            &[
                "TotalRowCount",
                "TotalOriginalSize",
                "TotalExtentSize",
                "RetentionPolicy",
                "CachingPolicy",
            ],
            &[&[
                "10",
                "1000",
                "250",
                r#"{"SoftDeletePeriod":"10.00:00:00","Recoverability":"Enabled"}"#,
                r#"{"DataHotSpan":{"Value":"3.00:00:00"},"IndexHotSpan":{"Value":"3.00:00:00"}}"#,
            ]],
        );
        let details = parse_details(&table).expect("one row");
        assert_eq!(details.rows, Some(10));
        assert_eq!(details.hot_rows, None);
        assert_eq!(details.retention_days, Some(10.0));
        assert_eq!(details.hot_days, Some(3.0));
        assert_eq!(
            compression(details.original_bytes, details.stored_bytes),
            Some(4.0)
        );
        assert_eq!(compression(Some(1.0), Some(0.0)), None);
        assert_eq!(parse_details(&RawTable::default()), None);
    }

    #[test]
    fn columns_with_odd_names_are_read() {
        let table = RawTable::from_text(&["Schema"], &[&[r"a:string,['b, c\'s']:long"]]);
        assert_eq!(
            parse_columns(&table),
            Some(vec![column("a", "string"), column("b, c's", "long")])
        );
    }

    #[test]
    fn a_wide_table_takes_several_queries_and_names_are_quoted() {
        let mut columns: Vec<Column> = (0..41).map(|i| column(&format!("x{i}"), "long")).collect();
        columns[0].name = "a'] | count //".to_string();
        let queries = profile_queries("T's", &columns, Sample::Rows(10_000));
        assert_eq!(queries.len(), 3);
        assert!(queries[0].starts_with(
            r"let s = materialize(['T\'s'] | sample 10000 | project c0 = ['a\'] | count //'], "
        ));
        assert!(queries[2].contains("Ordinal = 40"));
        let whole = profile_queries("T", &columns, Sample::WholeTable);
        assert!(!whole[0].contains("sample"));
    }

    #[test]
    fn only_aggregates_stand_in_the_summary() {
        let leg = column_leg(0, "dynamic");
        let (summary, rest) = leg.split_once("| extend").expect("extend");
        assert!(!summary.contains("Min ="), "{leg}");
        assert!(rest.contains("Min = ''"), "{leg}");
        assert!(leg.contains("dcountif(tostring(c0)"), "{leg}");
        assert!(column_leg(1, "string").contains("Longest = max(strlen(c1))"));
        assert!(column_leg(1, "long").contains("Max = tostring(max(c1))"));
        assert!(
            column_leg(1, "real").contains("Max = tostring(maxif(c1, not(isnan(c1))))"),
            "a NaN is not the greatest value"
        );
    }

    /// What a live cluster answers for a table nothing was loaded into.
    #[test]
    fn an_empty_table_has_no_newest_data() {
        let table = RawTable::from_text(
            &[
                "TotalExtents",
                "MinExtentsCreationTime",
                "MaxExtentsCreationTime",
            ],
            &[&["0", "", "0001-01-01T00:00:00Z"]],
        );
        let details = parse_details(&table).expect("one row");
        assert_eq!((details.oldest, details.newest), (None, None));
    }

    /// `dcount` said 10,057 for a column of 10,000 different values.
    #[test]
    fn distinct_values_never_exceed_the_values_read() {
        let columns = [column("a", "long")];
        let table = RawTable::from_text(
            &["Rows", "Missing", "Distinct", "Ordinal"],
            &[&["10000", "10", "10057", "0"]],
        );
        assert_eq!(parse_profile(&table, &columns)[&0].distinct, 9_990);
    }

    #[test]
    fn a_column_without_a_row_is_absent() {
        let columns = [column("a", "string"), column("b", "long")];
        let table = RawTable::from_text(
            &["Rows", "Missing", "Distinct", "Ordinal", "Min", "Top"],
            &[
                &[
                    "9",
                    "1",
                    "2",
                    "1",
                    "3",
                    r#"[{"v":"3","n":2},{"v":"4","n":6}]"#,
                ],
                &["9", "1", "2", "7", "3", "[]"],
            ],
        );
        let profile = parse_profile(&table, &columns);
        assert_eq!(profile.keys().copied().collect::<Vec<_>>(), vec![1]);
        assert_eq!(profile[&1].top[0], ("4".to_string(), 6));
        assert_eq!(profile[&1].max, None);
    }

    #[test]
    fn volume_needs_a_day_of_data() {
        let read = |days: &str| {
            parse_volume(&RawTable::from_text(
                &["Original", "Stored", "Days"],
                &[&["3000", "300", days]],
            ))
        };
        assert_eq!(read("0.5"), None);
        assert_eq!(read("30").map(|v| v.original_bytes_per_day), Some(100.0));
        assert_eq!(parse_volume(&RawTable::default()), None);
    }

    #[test]
    fn size_grows_to_what_retention_keeps() {
        let input = SizeInput {
            original_bytes_per_day: 1000.0,
            compression: 10.0,
            retention_days: Some(50.0),
            hot_days: Some(7.0),
            current_bytes: 1000.0,
            current_age_days: Some(10.0),
        };
        let forecast = forecast_size(&input, &[0, 40, 45, 50, 365]).expect("valid");
        // Ten days of data are kept whole for 40 days, then age out.
        assert_eq!(
            forecast.points,
            vec![
                (0, 1000.0),
                (40, 5000.0),
                (45, 5000.0),
                (50, 5000.0),
                (365, 5000.0)
            ]
        );
        assert_eq!(forecast.steady_bytes, Some(5000.0));
        assert_eq!(forecast.steady_hot_bytes, Some(700.0));

        let forever = SizeInput {
            retention_days: None,
            ..input
        };
        let forecast = forecast_size(&forever, &[100]).expect("valid");
        assert_eq!(forecast.points, vec![(100, 11_000.0)]);
        assert_eq!(forecast.steady_bytes, None);

        let nonsense = SizeInput {
            compression: 0.0,
            ..input
        };
        assert_eq!(forecast_size(&nonsense, &[1]), None);
        assert_eq!(limit_days(Some(365_000.0)), None);
    }
}
