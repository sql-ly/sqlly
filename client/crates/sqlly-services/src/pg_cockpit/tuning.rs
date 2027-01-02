//! Recall of an approximate index, measured against an exact scan, and the
//! scripts that change an index or its search setting.
//!
//! A search setting belongs to the session. It is set with `SET LOCAL` in a
//! read-only transaction on a connection of its own, and only when the caller
//! says the user agreed: the read gate of the surfaces refuses a `SET` it does
//! not know, and a connection limited to reads refuses it in the driver.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use sqlly_core::ConnectionProfile;
use sqlly_intel::query::safety::classify_select_only_for;
use tokio_util::sync::CancellationToken;

use super::vectors::{
    Hit, IndexMethod, Metric, QueryVector, RowKey, TableSize, VectorColumn, VectorIndex,
    VectorKind, VectorTarget,
};
use super::{ExtVersion, cell, ident};
use crate::index_lab::{FrontierPoint, SourcedMetric, StatSource, compare_frontier};
use crate::query::EPHEMERAL_LANE_PREFIX;
use crate::tool_read::{ErrorMask, ReadError, ToolTable, read_table};
use crate::{QueryEvent, QueryExecutor};

/// Rows of the table used as queries.
pub const SAMPLE_QUERIES: usize = 20;
/// Largest value either setting takes in one step of a sweep.
const MAX_EF_SEARCH: u32 = 1_000;

/// The session setting that trades recall for time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchSetting {
    pub method: IndexMethod,
    pub value: u32,
}

impl SearchSetting {
    pub fn parameter(method: IndexMethod) -> &'static str {
        match method {
            IndexMethod::Hnsw => "hnsw.ef_search",
            IndexMethod::Ivfflat => "ivfflat.probes",
        }
    }

    pub fn assignment(self) -> String {
        format!("{} = {}", Self::parameter(self.method), self.value)
    }
}

/// Settings worth measuring for `k` neighbours. An HNSW scan returns at most
/// `ef_search` rows, so none is below `k`. With `probes` equal to `lists` the
/// planner leaves the index alone, so that is left out.
pub fn sweep(index: &VectorIndex, k: usize) -> Vec<SearchSetting> {
    let k = u32::try_from(k).unwrap_or(MAX_EF_SEARCH);
    let mut values: Vec<u32> = match index.method {
        // One more than `k`: the row itself is found too.
        IndexMethod::Hnsw => [k + 1, 40, 80, 160, 320, 640]
            .into_iter()
            .filter(|value| (k + 1..=MAX_EF_SEARCH).contains(value))
            .collect(),
        IndexMethod::Ivfflat => {
            let lists = index.lists();
            let root = f64::from(lists).sqrt().round() as u32;
            [1, root / 2, root, root * 2, root * 4, lists / 2]
                .into_iter()
                .filter(|value| (1..lists).contains(value))
                .collect()
        }
    };
    values.sort_unstable();
    values.dedup();
    values
        .into_iter()
        .map(|value| SearchSetting {
            method: index.method,
            value,
        })
        .collect()
}

/// Rows a sample by page reads at least: a page holds many rows or few, and a
/// sample of less than one page is often empty.
const MIN_SAMPLED: usize = 1_000;

/// Keys of random rows. A large table is sampled by page, which is fast and
/// takes neighbours in storage together. `more` is read next to the key: SQL
/// over the table's columns, and the name of each.
///
/// Only the picked rows are turned into text. A long vector is stored outside
/// its row, so the others are not read.
pub fn sample_sql(
    target: &VectorTarget,
    size: TableSize,
    count: usize,
    more: &[(&str, &str)],
) -> String {
    let by_page = match size.rows {
        Some(rows) if size.sampled_by_page() => {
            let sampled = count.saturating_mul(10).max(MIN_SAMPLED);
            let percent = (sampled as f64 * 100.0 / rows as f64).clamp(0.0001, 100.0);
            format!(" TABLESAMPLE SYSTEM ({percent:.4})")
        }
        _ => String::new(),
    };
    let partial = target
        .predicate
        .as_ref()
        .map(|p| format!(" AND ({p})"))
        .unwrap_or_default();
    let mut parts = target.key.parts();
    parts.extend(
        more.iter()
            .map(|(expr, name)| (expr.to_string(), name.to_string())),
    );
    let list = |part: &dyn Fn(&(String, String)) -> String| {
        parts.iter().map(part).collect::<Vec<_>>().join(", ")
    };
    format!(
        "SELECT {} FROM (SELECT {} FROM {}{by_page} WHERE {} IS NOT NULL{partial} \
         ORDER BY random() LIMIT {count}) AS sampled",
        list(&|(_, name)| format!("{name}::text AS {name}")),
        list(&|(expr, name)| format!("{expr} AS {name}")),
        target.table_sql(),
        target.expr,
    )
}

/// The neighbours of every sampled row in one statement. One more than `k`,
/// because each row is its own nearest neighbour.
fn neighbours_sql(
    target: &VectorTarget,
    metric: Metric,
    queries: &[Vec<String>],
    k: usize,
    exact: bool,
) -> Option<String> {
    let rows: Vec<String> = queries
        .iter()
        .enumerate()
        .map(|(n, key)| {
            let vector = QueryVector::Row(key.clone()).sql(target)?;
            Some(format!("({n}, {vector})"))
        })
        .collect::<Option<_>>()?;
    let distance = format!(
        "{} OPERATOR({}.{}) sqlly_query.v",
        target.expr,
        ident(&target.ext_schema),
        metric.operator()
    );
    let mut conditions: Vec<String> = target.predicate.iter().map(|p| format!("({p})")).collect();
    let order = if exact {
        conditions.push(format!("{} IS NOT NULL", target.expr));
        format!("({distance})::float8 + 0::float8")
    } else {
        distance.clone()
    };
    let filter = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    Some(format!(
        "SELECT sqlly_query.n::text AS n, found.* FROM (VALUES {}) AS sqlly_query(n, v) \
         CROSS JOIN LATERAL (SELECT {}, ({distance})::float8 AS distance FROM {}{filter} \
         ORDER BY {order} LIMIT {}) found",
        rows.join(", "),
        target.key.select_list(),
        target.table_sql(),
        k + 1
    ))
}

type Neighbours = HashMap<usize, Vec<Hit>>;

/// Per query, nearest first, without the row itself.
fn read_neighbours(table: &ToolTable, key: &RowKey, queries: &[Vec<String>]) -> Neighbours {
    let mut found = Neighbours::new();
    for row in 0..table.rows.len() {
        let number = cell(table, row, "n").and_then(|n| n.parse::<usize>().ok());
        let (Some(n), Some(row_key)) = (number, key.read(table, row)) else {
            continue;
        };
        // The cosine distance of a zero vector is NaN.
        let distance = table
            .number(row, &["distance"])
            .filter(|distance| distance.is_finite());
        if distance.is_none() || queries.get(n) == Some(&row_key) {
            continue;
        }
        found.entry(n).or_default().push(Hit {
            key: row_key,
            label: None,
            distance,
        });
    }
    for hits in found.values_mut() {
        hits.sort_by(|a, b| {
            a.distance
                .unwrap_or(f64::MAX)
                .total_cmp(&b.distance.unwrap_or(f64::MAX))
        });
    }
    found
}

/// Share of the true `k` neighbours the index found, over all queries. A row
/// as near as the last true neighbour counts: between equals the index may
/// pick another one. `None` when the exact scan found nothing.
fn recall(exact: &Neighbours, found: &Neighbours, k: usize) -> Option<f64> {
    let (mut hits, mut wanted) = (0usize, 0usize);
    for (n, truth) in exact {
        let truth = &truth[..truth.len().min(k)];
        let Some(limit) = truth.last().and_then(|hit| hit.distance) else {
            continue;
        };
        let slack = limit.abs() * 1e-9 + 1e-12;
        wanted += truth.len();
        hits += found.get(n).map_or(0, |found| {
            found
                .iter()
                .take(truth.len())
                .filter(|hit| hit.distance.is_some_and(|d| d <= limit + slack))
                .count()
        });
    }
    (wanted > 0).then(|| hits as f64 / wanted as f64)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Measurement {
    /// `None`: the session's own setting, left alone.
    pub setting: Option<SearchSetting>,
    pub recall: Option<f64>,
    /// Server time of one search, averaged, with the pages already in memory.
    pub average_ms: Option<f64>,
    /// `Some(false)`: the planner took another path, so this says nothing
    /// about the index. `None`: the plan was not read.
    pub used_index: Option<bool>,
    /// No other measured setting is both as fast and as accurate.
    pub best_trade: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecallReport {
    pub queries: usize,
    pub k: usize,
    pub measurements: Vec<Measurement>,
}

impl RecallReport {
    /// The smallest setting that reached `target`.
    pub fn first_reaching(&self, target: f64) -> Option<SearchSetting> {
        self.measurements
            .iter()
            .filter(|m| m.used_index == Some(true) && m.recall.is_some_and(|r| r >= target))
            .filter_map(|m| m.setting)
            .min_by_key(|setting| setting.value)
    }
}

/// Measure `index`. With `settings` empty only the session's own setting is
/// measured, by plain reads. Otherwise the user agreed to the settings, and
/// each one gets a connection of its own. `locked`: the connection is marked
/// production or limited to reads, so its settings stay as they are.
// Each argument is a different thing the measurement needs.
#[allow(clippy::too_many_arguments)]
pub async fn measure_recall(
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    index: VectorIndex,
    k: usize,
    settings: Vec<SearchSetting>,
    locked: bool,
    mask: ErrorMask,
    cancel: CancellationToken,
) -> Result<RecallReport, ReadError> {
    if locked && !settings.is_empty() {
        return Err(ReadError::NotARead(
            "the connection is marked production or limited to reads, and this changes settings"
                .to_string(),
        ));
    }
    // The searches hold keys read from the table. This names the same columns
    // without a value, so an error cannot keep a key because a search said it.
    let more = [(index.target.expr.as_str(), "embedding")];
    let names = sample_sql(&index.target, index.size, SAMPLE_QUERIES, &more);
    measure(executor, profile, index, k, settings, cancel)
        .await
        .map_err(|error| mask.error(&names, error))
}

async fn measure(
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    index: VectorIndex,
    k: usize,
    settings: Vec<SearchSetting>,
    cancel: CancellationToken,
) -> Result<RecallReport, ReadError> {
    let target = &index.target;
    let sample = read_table(
        executor.clone(),
        &profile,
        &sample_sql(target, index.size, SAMPLE_QUERIES, &[]),
        SAMPLE_QUERIES,
        &cancel,
    )
    .await?;
    let queries: Vec<Vec<String>> = (0..sample.rows.len())
        .filter_map(|row| target.key.read(&sample, row))
        .collect();
    if queries.is_empty() {
        return Ok(RecallReport {
            k,
            ..RecallReport::default()
        });
    }
    let statement = |exact| {
        neighbours_sql(target, index.metric, &queries, k, exact)
            .ok_or_else(|| ReadError::Failed("row key does not fit the table".to_string()))
    };
    let cap = queries.len() * (k + 1);
    let truth = read_table(executor.clone(), &profile, &statement(true)?, cap, &cancel).await?;
    let truth = read_neighbours(&truth, &target.key, &queries);
    let planned = statement(false)?;

    let mut measurements = Vec::new();
    if settings.is_empty() {
        // The plan only, so nothing runs twice.
        let explain = format!("EXPLAIN (FORMAT JSON) {planned}");
        let plan = match read_table(executor.clone(), &profile, &explain, 10_000, &cancel).await {
            Ok(plan) => plan_text(&plan),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            Err(_) => String::new(),
        };
        let plan = PlanFacts::parse(&plan, &index.name, index.partitioned);
        let found = read_table(executor, &profile, &planned, cap, &cancel).await?;
        let found = read_neighbours(&found, &target.key, &queries);
        measurements.push(Measurement {
            setting: None,
            recall: recall(&truth, &found, k),
            average_ms: None,
            used_index: plan.used_index,
            best_trade: false,
        });
    } else {
        for setting in settings {
            let (found, plan) =
                run_with_setting(&*executor, &profile, setting, &planned, cap, &cancel).await?;
            let found = read_neighbours(&found, &target.key, &queries);
            let plan = PlanFacts::parse(&plan, &index.name, index.partitioned);
            measurements.push(Measurement {
                setting: Some(setting),
                recall: recall(&truth, &found, k),
                average_ms: plan.total_ms.map(|ms| ms / queries.len() as f64),
                used_index: plan.used_index,
                best_trade: false,
            });
        }
        mark_best_trades(&mut measurements);
    }
    Ok(RecallReport {
        queries: queries.len(),
        k,
        measurements,
    })
}

fn mark_best_trades(measurements: &mut [Measurement]) {
    let metric = |value: Option<f64>| match value {
        Some(value) => SourcedMetric::available(value, StatSource::Measured),
        None => SourcedMetric::not_applicable("not measured"),
    };
    let points: Vec<FrontierPoint> = measurements
        .iter()
        .enumerate()
        .map(|(i, m)| FrontierPoint {
            configuration_id: i.to_string(),
            recall_at_k: metric(m.recall),
            latency_nanos: metric(m.average_ms.map(|ms| ms * 1e6)),
            exclusion_reason: (m.used_index != Some(true)).then(|| "index not used".to_string()),
        })
        .collect();
    for entry in compare_frontier(&points) {
        if let Some(m) = entry
            .configuration_id
            .parse::<usize>()
            .ok()
            .and_then(|i| measurements.get_mut(i))
        {
            m.best_trade = entry.pareto_optimal;
        }
    }
}

/// What runs for one setting: the search, then the same search timed.
fn measured_batch(setting: SearchSetting, select: &str, already_wrapped: bool) -> String {
    let body = format!(
        "SET LOCAL {};\n{select};\nEXPLAIN (ANALYZE, TIMING OFF, FORMAT JSON) {select};",
        setting.assignment()
    );
    if already_wrapped {
        body
    } else {
        format!("BEGIN READ ONLY;\n{body}\nROLLBACK;")
    }
}

fn plan_text(table: &ToolTable) -> String {
    (0..table.rows.len())
        .filter_map(|row| cell(table, row, "QUERY PLAN"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn run_with_setting(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    setting: SearchSetting,
    select: &str,
    cap: usize,
    cancel: &CancellationToken,
) -> Result<(ToolTable, String), ReadError> {
    let verdict = classify_select_only_for(profile.database_type, select);
    if !verdict.select_only {
        return Err(ReadError::NotARead(verdict.reason.unwrap_or_default()));
    }
    // The policy that rolls every run back refuses a BEGIN of ours.
    let batch = measured_batch(setting, select, profile.auto_wrap_rollback);
    let lane = format!("{EPHEMERAL_LANE_PREFIX}pg-cockpit-{}", uuid::Uuid::new_v4());
    let tables = collect(executor, profile, &lane, &batch, cap, cancel).await?;
    let mut found = None;
    let mut plan = String::new();
    for table in tables {
        if table.column(&["QUERY PLAN"]).is_some() {
            plan = plan_text(&table);
        } else if table.column(&["distance"]).is_some() {
            found = Some(table);
        }
    }
    Ok((found.ok_or(ReadError::EndedEarly)?, plan))
}

async fn collect(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    lane: &str,
    batch: &str,
    cap: usize,
    cancel: &CancellationToken,
) -> Result<Vec<ToolTable>, ReadError> {
    let mut handle = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ReadError::Cancelled),
        handle = executor.execute_full_values(profile, Some(lane), batch, 256) => {
            handle.map_err(|e| ReadError::Failed(e.to_string()))?
        }
    };
    let mut tables: BTreeMap<usize, ToolTable> = BTreeMap::new();
    loop {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = executor.cancel(&handle.task_id).await;
                return Err(ReadError::Cancelled);
            }
            event = handle.events.recv() => event,
        };
        match event {
            Some(QueryEvent::ResultSet { index, columns }) => {
                tables.entry(index).or_default().columns = columns;
            }
            Some(QueryEvent::Rows { index, rows }) => {
                let table = tables.entry(index).or_default();
                let room = cap.max(1).saturating_sub(table.rows.len());
                table.truncated |= rows.len() > room;
                table.rows.extend(rows.into_iter().take(room));
            }
            Some(QueryEvent::Error { message }) => return Err(ReadError::Failed(message)),
            Some(QueryEvent::Cancelled) => return Err(ReadError::Cancelled),
            Some(QueryEvent::Completed { .. }) => return Ok(tables.into_values().collect()),
            Some(_) => {}
            None => return Err(ReadError::EndedEarly),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PlanFacts {
    total_ms: Option<f64>,
    used_index: Option<bool>,
}

impl PlanFacts {
    fn parse(json: &str, index_name: &str, partitioned: bool) -> Self {
        let Ok(plan) = serde_json::from_str::<serde_json::Value>(json) else {
            return Self::default();
        };
        Self {
            total_ms: plan
                .pointer("/0/Execution Time")
                .and_then(serde_json::Value::as_f64),
            used_index: Some(names_index(&plan, index_name, partitioned)),
        }
    }
}

/// On a partitioned table each partition has an index of its own name, so
/// there any index scan ordered by the distance counts.
fn names_index(value: &serde_json::Value, index_name: &str, partitioned: bool) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            let named = map.get("Index Name").and_then(|name| name.as_str());
            named == Some(index_name)
                || (partitioned && named.is_some() && map.contains_key("Order By"))
                || map
                    .values()
                    .any(|value| names_index(value, index_name, partitioned))
        }
        serde_json::Value::Array(list) => list
            .iter()
            .any(|value| names_index(value, index_name, partitioned)),
        _ => false,
    }
}

pub fn setting_script(setting: SearchSetting, database: &str) -> String {
    let assignment = setting.assignment();
    format!(
        "-- This session:\nSET {assignment};\n\n-- Every new session of the database:\n\
         -- ALTER DATABASE {} SET {assignment};\n",
        ident(database).replace(['\n', '\r'], " ")
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexDraft {
    pub method: IndexMethod,
    pub metric: Metric,
    pub m: u32,
    pub ef_construction: u32,
    pub lists: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexProblem {
    /// The column takes any length, and an index needs one.
    NoDimensions,
    TooManyDimensions(u32),
    /// The installed pgvector is older than this.
    NeedsVersion(u32, u32),
    /// IVFFlat has no such operator class.
    MetricNotSupported,
    BadM,
    BadEfConstruction,
    BadLists,
}

/// `rows / 1000`, or the square root above a million rows.
pub fn suggested_lists(rows: Option<u64>) -> u32 {
    let rows = rows.unwrap_or(0);
    let lists = if rows > 1_000_000 {
        (rows as f64).sqrt() as u64
    } else {
        rows / 1_000
    };
    u32::try_from(lists).unwrap_or(32_768).clamp(10, 32_768)
}

/// A vector longer than an index takes is indexed as `halfvec`; searches must
/// then use the same cast.
const MAX_VECTOR: u32 = 2_000;
const MAX_HALFVEC: u32 = 4_000;

const WRITES_WAIT: &str =
    "-- Writes to the table wait until this is done. Run it at a quiet time.\n";
const ALL_WAIT: &str = "-- Reads and writes of the table wait until this is done. It cannot start \
                        while a transaction is using the table.\n";

pub fn create_index_script(
    column: &VectorColumn,
    draft: &IndexDraft,
) -> Result<String, IndexProblem> {
    let target = &column.target;
    let version = column.version;
    let needs = |major, minor| {
        if version < ExtVersion(major, minor) {
            Err(IndexProblem::NeedsVersion(major, minor))
        } else {
            Ok(())
        }
    };
    if draft.method == IndexMethod::Hnsw {
        needs(0, 5)?;
    }
    if draft.metric == Metric::L1 {
        needs(0, 7)?;
    }
    if draft.method == IndexMethod::Ivfflat
        && (draft.metric == Metric::L1 || target.kind == VectorKind::Sparsevec)
    {
        return Err(IndexProblem::MetricNotSupported);
    }
    let mut kind = target.kind;
    let mut key = target.expr.clone();
    // The limit of a sparsevec is on its non-zero elements, which only the
    // build can see.
    if target.kind != VectorKind::Sparsevec {
        let dimensions = column.dimensions.ok_or(IndexProblem::NoDimensions)?;
        if dimensions > MAX_HALFVEC {
            return Err(IndexProblem::TooManyDimensions(MAX_HALFVEC));
        }
        if target.kind == VectorKind::Vector && dimensions > MAX_VECTOR {
            needs(0, 7)?;
            kind = VectorKind::Halfvec;
            key = format!(
                "({}::{}.halfvec({dimensions}))",
                target.expr,
                ident(&target.ext_schema)
            );
        }
    }
    let (method, options) = match draft.method {
        IndexMethod::Hnsw => {
            if !(2..=100).contains(&draft.m) {
                return Err(IndexProblem::BadM);
            }
            if !(4..=1_000).contains(&draft.ef_construction) || draft.ef_construction < 2 * draft.m
            {
                return Err(IndexProblem::BadEfConstruction);
            }
            (
                "hnsw",
                format!(
                    "m = {}, ef_construction = {}",
                    draft.m, draft.ef_construction
                ),
            )
        }
        IndexMethod::Ivfflat => {
            if !(1..=32_768).contains(&draft.lists) {
                return Err(IndexProblem::BadLists);
            }
            ("ivfflat", format!("lists = {}", draft.lists))
        }
    };
    // A partitioned table takes no CONCURRENTLY.
    let (note, concurrently) = if column.partitioned {
        (WRITES_WAIT, "")
    } else {
        ("", "CONCURRENTLY ")
    };
    Ok(format!(
        "{note}CREATE INDEX {concurrently}ON {} USING {method} ({key} {}.{}) WITH ({options});\n",
        target.table_sql(),
        ident(&target.ext_schema),
        ident(&draft.metric.opclass(kind)),
    ))
}

fn index_path(index: &VectorIndex) -> String {
    format!("{}.{}", ident(&index.schema), ident(&index.name))
}

/// `REINDEX … CONCURRENTLY` came with PostgreSQL 12, and REINDEX of a
/// partitioned index with 14: `None` before that.
pub fn rebuild_script(index: &VectorIndex, server_version: u32) -> Option<String> {
    if index.partitioned && server_version < 140_000 {
        return None;
    }
    let (note, concurrently) = if server_version >= 120_000 {
        ("", "CONCURRENTLY ")
    } else {
        (ALL_WAIT, "")
    };
    Some(format!(
        "{note}REINDEX INDEX {concurrently}{};\n",
        index_path(index)
    ))
}

pub fn drop_script(index: &VectorIndex) -> String {
    let (note, concurrently) = if index.partitioned {
        (ALL_WAIT, "")
    } else {
        ("", "CONCURRENTLY ")
    };
    format!("{note}DROP INDEX {concurrently}{};\n", index_path(index))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{assert_read, table};
    use super::super::vectors::tests::column;
    use super::*;

    fn index(method: IndexMethod, options: &[&str]) -> VectorIndex {
        VectorIndex {
            target: column().target,
            schema: "app".into(),
            name: "docs_idx".into(),
            method,
            metric: Metric::Cosine,
            options: options.iter().map(ToString::to_string).collect(),
            valid: true,
            bytes: None,
            size: TableSize::default(),
            partitioned: false,
            scans: None,
            current: None,
        }
    }

    fn values(settings: &[SearchSetting]) -> Vec<u32> {
        settings.iter().map(|s| s.value).collect()
    }

    #[tokio::test]
    async fn an_error_shows_no_masked_key_the_searches_were_given() {
        use crate::tool_read::test_support::{Failing, mask_of, postgres};
        let hnsw = || index(IndexMethod::Hnsw, &[]);
        for settings in [Vec::new(), sweep(&hnsw(), 10)] {
            let sample = table(&["k0"], &[&[Some("hunter2")]]);
            let truth = table(&["n", "k0", "distance"], &[]);
            let server = Failing::new(vec![sample, truth], "invalid value: \"hunter2\"");
            let stop = CancellationToken::new();
            let found = measure_recall(
                server,
                postgres(),
                hnsw(),
                10,
                settings,
                false,
                mask_of("id"),
                stop,
            );
            let error = found.await.unwrap_err();
            assert!(matches!(error, ReadError::Failed(_)), "{error}");
            assert!(!error.to_string().contains("hunter2"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_locked_connection_keeps_its_settings_and_nothing_is_sent() {
        use crate::tool_read::test_support::{Failing, mask_of, postgres};
        let hnsw = || index(IndexMethod::Hnsw, &[]);
        for (settings, refused) in [(sweep(&hnsw(), 10), true), (Vec::new(), false)] {
            // It answers every statement with this error.
            let server = Failing::new(Vec::new(), "sent");
            let stop = CancellationToken::new();
            let mask = mask_of("other");
            let error = measure_recall(server, postgres(), hnsw(), 10, settings, true, mask, stop)
                .await
                .unwrap_err();
            assert_eq!(matches!(error, ReadError::NotARead(_)), refused, "{error}");
        }
    }

    #[test]
    fn a_sample_of_a_large_table_takes_enough_pages_to_find_a_row() {
        let target = column().target;
        let percent = |count: usize, rows: u64| {
            let size = TableSize {
                rows: Some(rows),
                bytes: None,
            };
            let sql = sample_sql(&target, size, count, &[]);
            let (_, rest) = sql.split_once("TABLESAMPLE SYSTEM (").unwrap();
            rest.split_once(')').unwrap().0.parse::<f64>().unwrap()
        };
        assert!(percent(1, 10_000_000) >= 0.01);
        assert!(percent(1, 100_000_000) >= 0.001);
        // A map of 2,000 points looks at 20,000 rows.
        assert!(percent(2_000, 10_000_000) <= 0.2);
    }

    #[test]
    fn a_sweep_never_asks_for_fewer_candidates_than_neighbours() {
        let hnsw = index(IndexMethod::Hnsw, &[]);
        assert_eq!(values(&sweep(&hnsw, 10)), [11, 40, 80, 160, 320, 640]);
        assert_eq!(values(&sweep(&hnsw, 100)), [101, 160, 320, 640]);
        let ivf = index(IndexMethod::Ivfflat, &["lists=16"]);
        assert_eq!(values(&sweep(&ivf, 10)), [1, 2, 4, 8]);
        assert!(sweep(&index(IndexMethod::Ivfflat, &["lists=1"]), 10).is_empty());
    }

    #[test]
    fn both_searches_are_reads_and_the_batch_undoes_its_setting() {
        let target = column().target;
        let queries = vec![vec!["1".to_string()], vec!["2".to_string()]];
        let planned = neighbours_sql(&target, Metric::Cosine, &queries, 5, false).unwrap();
        let exact = neighbours_sql(&target, Metric::Cosine, &queries, 5, true).unwrap();
        assert_read(&planned);
        assert_read(&exact);
        assert!(exact.contains("+ 0::float8"));
        assert!(!planned.contains("+ 0::float8"));
        assert!(planned.contains("LIMIT 6"));
        assert_read(&sample_sql(&target, TableSize::default(), 20, &[]));
        let big = TableSize {
            rows: Some(10_000_000),
            bytes: None,
        };
        assert!(sample_sql(&target, big, 20, &[]).contains("TABLESAMPLE SYSTEM (0.0100)"));

        let setting = SearchSetting {
            method: IndexMethod::Hnsw,
            value: 80,
        };
        let batch = measured_batch(setting, "SELECT 1", false);
        assert!(batch.starts_with("BEGIN READ ONLY;\nSET LOCAL hnsw.ef_search = 80;"));
        assert!(batch.ends_with("ROLLBACK;"));
        assert!(!measured_batch(setting, "SELECT 1", true).contains("BEGIN"));
    }

    fn neighbours(rows: &[(&str, &str, &str)]) -> Neighbours {
        let rows: Vec<[Option<&str>; 3]> = rows
            .iter()
            .map(|(n, key, distance)| [Some(*n), Some(*key), Some(*distance)])
            .collect();
        let rows: Vec<&[Option<&str>]> = rows.iter().map(|row| row.as_slice()).collect();
        read_neighbours(
            &table(&["n", "k0", "distance"], &rows),
            &RowKey::Primary(vec!["id".into()]),
            &[vec!["self".to_string()], vec!["other".to_string()]],
        )
    }

    #[test]
    fn recall_ignores_the_row_itself_and_accepts_ties() {
        let truth = neighbours(&[("0", "b", "0.2"), ("0", "self", "0"), ("0", "a", "0.1")]);
        assert_eq!(truth[&0].len(), 2);
        let tie = neighbours(&[("0", "a", "0.1"), ("0", "c", "0.2")]);
        assert_eq!(recall(&truth, &tie, 2), Some(1.0));
        let worse = neighbours(&[("0", "a", "0.1"), ("0", "d", "0.9")]);
        assert_eq!(recall(&truth, &worse, 2), Some(0.5));
        assert_eq!(recall(&truth, &Neighbours::new(), 2), Some(0.0));
        assert_eq!(recall(&Neighbours::new(), &tie, 2), None);
    }

    #[test]
    fn a_plan_that_left_the_index_alone_is_never_recommended() {
        let seq = r#"[{"Plan":{"Node Type":"Sort","Plans":[{"Node Type":"Seq Scan"}]},"Execution Time":12.5}]"#;
        let facts = PlanFacts::parse(seq, "docs_idx", false);
        assert_eq!(facts.total_ms, Some(12.5));
        assert_eq!(facts.used_index, Some(false));
        let used = r#"[{"Plan":{"Plans":[{"Index Name":"docs_idx"}]},"Execution Time":1}]"#;
        assert_eq!(
            PlanFacts::parse(used, "docs_idx", false).used_index,
            Some(true)
        );
        // Another vector index of the table answered.
        let other = r#"[{"Plan":{"Plans":[{"Index Name":"docs_ivf","Order By":"(v <=> q.v)"}]},"Execution Time":1}]"#;
        let used = |partitioned| PlanFacts::parse(other, "docs_idx", partitioned).used_index;
        assert_eq!(used(false), Some(false));
        assert_eq!(used(true), Some(true), "a partition's own index");
        assert_eq!(PlanFacts::parse("", "docs_idx", false).used_index, None);

        let measured = |value, recall, ms, used| Measurement {
            setting: Some(SearchSetting {
                method: IndexMethod::Hnsw,
                value,
            }),
            recall: Some(recall),
            average_ms: Some(ms),
            used_index: Some(used),
            best_trade: false,
        };
        let mut all = vec![
            measured(40, 0.8, 1.0, true),
            measured(80, 0.97, 2.0, true),
            measured(160, 0.97, 4.0, true),
            measured(20, 1.0, 0.1, false),
        ];
        mark_best_trades(&mut all);
        let best: Vec<bool> = all.iter().map(|m| m.best_trade).collect();
        assert_eq!(best, [true, true, false, false]);
        let report = RecallReport {
            queries: 20,
            k: 10,
            measurements: all,
        };
        assert_eq!(report.first_reaching(0.95).map(|s| s.value), Some(80));
        assert_eq!(report.first_reaching(0.99), None);
    }

    fn draft(method: IndexMethod) -> IndexDraft {
        IndexDraft {
            method,
            metric: Metric::Cosine,
            m: 16,
            ef_construction: 64,
            lists: 100,
        }
    }

    #[test]
    fn index_scripts_respect_the_limits_of_the_installed_version() {
        let mut column = column();
        assert_eq!(
            create_index_script(&column, &draft(IndexMethod::Hnsw)).unwrap(),
            "CREATE INDEX CONCURRENTLY ON \"app\".\"docs\" USING hnsw \
             (\"embedding\" \"ext\".\"vector_cosine_ops\") WITH (m = 16, ef_construction = 64);\n"
        );
        column.dimensions = Some(3_072);
        assert!(
            create_index_script(&column, &draft(IndexMethod::Hnsw))
                .unwrap()
                .contains(
                    "((\"embedding\"::\"ext\".halfvec(3072)) \"ext\".\"halfvec_cosine_ops\")"
                )
        );
        column.version = ExtVersion(0, 6);
        assert_eq!(
            create_index_script(&column, &draft(IndexMethod::Hnsw)),
            Err(IndexProblem::NeedsVersion(0, 7))
        );
        column.version = ExtVersion(0, 4);
        assert_eq!(
            create_index_script(&column, &draft(IndexMethod::Hnsw)),
            Err(IndexProblem::NeedsVersion(0, 5))
        );
        column.dimensions = None;
        assert_eq!(
            create_index_script(&column, &draft(IndexMethod::Ivfflat)),
            Err(IndexProblem::NoDimensions)
        );
        let mut small = draft(IndexMethod::Hnsw);
        small.ef_construction = 20;
        column.version = ExtVersion(0, 8);
        column.dimensions = Some(3);
        assert_eq!(
            create_index_script(&column, &small),
            Err(IndexProblem::BadEfConstruction)
        );
    }

    #[test]
    fn a_partitioned_index_is_rebuilt_only_where_the_server_can() {
        let mut index = index(IndexMethod::Hnsw, &[]);
        let sql = |index: &VectorIndex, version| rebuild_script(index, version);
        assert_eq!(
            sql(&index, 110_000).unwrap(),
            format!("{ALL_WAIT}REINDEX INDEX \"app\".\"docs_idx\";\n")
        );
        assert!(!drop_script(&index).contains("--"));
        index.partitioned = true;
        assert_eq!(
            drop_script(&index),
            format!("{ALL_WAIT}DROP INDEX \"app\".\"docs_idx\";\n")
        );
        assert_eq!(sql(&index, 130_000), None);
        assert_eq!(
            sql(&index, 140_000).unwrap(),
            "REINDEX INDEX CONCURRENTLY \"app\".\"docs_idx\";\n"
        );
    }

    #[test]
    fn list_suggestions_follow_the_documented_rule() {
        assert_eq!(suggested_lists(Some(500_000)), 500);
        assert_eq!(suggested_lists(Some(4_000_000)), 2_000);
        assert_eq!(suggested_lists(None), 10);
    }
}
