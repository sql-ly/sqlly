//! Charts of boards as the Server Dashboard shows them, and the move of the
//! old chart library into boards.
//!
//! There is one place a chart is kept: a board tile ([`BoardStore`]).
//! [`SavedChartStore`] is a view on those tiles, so a chart pinned to a
//! connection's Server Dashboard is the same chart as on its board.
//!
//! Desktop-only: boards live on the local filesystem.

#![cfg(not(target_arch = "wasm32"))]

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use sqlly_core::DatabaseType;
use sqlly_datatable::{ChartAggregate, ChartConfig, ChartOrder};
use sqlly_services::boards::{
    Board, BoardError, BoardStore, MAX_NAME, MAX_TILES, Tile, TileView, params, statement_of_result,
};
use sqlly_services::report::chart::{
    Aggregate, ChartKind, ChartSpec, Encoding, Sort, SortBy, TopN,
};
use uuid::Uuid;

use crate::notebook::visual::chart_map::{grid_aggregate, grid_kind};
use crate::result_chart::{
    ResultChartSpec, chart_comment_body, parse_chart_body, update_or_insert_chart_comment,
};

/// Newest version of the old chart library and of the pin list this app reads.
/// A file written by a newer app is left untouched and reported.
pub const STORE_VERSION: u32 = 1;

/// The chart library before boards. Read once, never changed.
pub const STORE_FILE_NAME: &str = "saved-charts.json";

/// Dashboard auto-refresh choices; `None` = manual only. Longer than the
/// per-tab result auto-refresh menu because a dashboard fans out one query
/// per tile.
pub const REFRESH_CHOICES: [Option<u64>; 5] = [None, Some(30), Some(60), Some(300), Some(900)];

/// Human label for a dashboard refresh interval.
pub fn refresh_label(secs: Option<u64>) -> String {
    match secs {
        None => crate::localization::text("results.saved_charts.manual_refresh"),
        Some(secs) if secs >= 60 && secs % 60 == 0 => crate::localization::format(
            "results.saved_charts.refresh_every_minutes",
            &[("minutes", &(secs / 60).to_string())],
        ),
        Some(secs) => crate::localization::format(
            "results.saved_charts.refresh_every_seconds",
            &[("seconds", &secs.to_string())],
        ),
    }
}

/// The next choice after `current` in [`REFRESH_CHOICES`] (wrapping), for a
/// cycle button.
pub fn next_refresh_choice(current: Option<u64>) -> Option<u64> {
    let index = REFRESH_CHOICES
        .iter()
        .position(|choice| *choice == current)
        .unwrap_or(0);
    REFRESH_CHOICES[(index + 1) % REFRESH_CHOICES.len()]
}

/// One saved chart.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct SavedChart {
    pub id: String,
    pub name: String,
    pub created_unix_ms: i64,
    pub updated_unix_ms: i64,
    /// Stable id of the connection profile the chart runs on (its UUID as
    /// text). `None` for entries saved before a profile was known.
    #[serde(default)]
    pub connection_id: Option<String>,
    /// Display name of that connection at save time (shown even when the
    /// profile has since been deleted).
    #[serde(default)]
    pub connection_name: String,
    #[serde(default)]
    pub database: Option<String>,
    /// The SQL text that produced the charted result set.
    pub sql: String,
    /// The chart layout as its `-- sqlly chart:` directive line — the app's
    /// stable, name-based serialization of a chart configuration.
    pub chart_directive: String,
    /// Dashboard auto-refresh interval in seconds; `None` = manual only.
    #[serde(default)]
    pub refresh_secs: Option<u64>,
    /// When the chart's query last ran (dashboard refresh or Open).
    #[serde(default)]
    pub last_run_unix_ms: Option<i64>,
}

impl SavedChart {
    /// The chart layout parsed back out of the stored directive.
    pub fn spec(&self) -> Option<ResultChartSpec> {
        let body = chart_comment_body(&self.chart_directive)?;
        parse_chart_body(body).ok()
    }

    /// Connection label for lists and tile headers: "Connection · database".
    pub fn location_label(&self) -> String {
        match self.database.as_deref().filter(|db| !db.is_empty()) {
            Some(db) => format!("{} · {db}", self.connection_name),
            None => self.connection_name.clone(),
        }
    }
}

/// The SQL to open a tile in a query tab so its result shows on the Chart tab
/// with the same layout.
pub fn chart_sql(sql: &str, spec: &ResultChartSpec) -> String {
    let body = strip_leading_view_directive(sql);
    format!(
        "-- sqlly view: chart\n{}",
        update_or_insert_chart_comment(&body, spec)
    )
}

/// Message on a widget whose SQL is not a read-only SELECT.
pub fn not_select_message() -> String {
    crate::localization::text("results.chart_dashboard.not_select")
}

/// File name of the per-connection dashboard widget pin list under the SQLLY
/// data directory.
pub const WIDGET_PINS_FILE_NAME: &str = "dashboard-widgets.json";

// ── Charts of the results grid and of boards ───────────────────────────────

/// A chart of the results grid as a board keeps it. The directive goes along,
/// so what the report chart cannot hold is not lost.
pub fn tile_view(spec: &ResultChartSpec) -> TileView {
    let kind = ChartKind::ALL
        .into_iter()
        .find(|k| grid_kind(*k) == Some(spec.kind))
        .unwrap_or_default();
    let mut chart = ChartSpec::new(kind);
    chart.x = spec.label_name.clone().map(Encoding::new);
    chart.y = spec.value_names.iter().map(Encoding::new).collect();
    chart.aggregate = match spec.aggregate {
        ChartAggregate::None => Aggregate::None,
        ChartAggregate::Sum => Aggregate::Sum,
        ChartAggregate::Average => Aggregate::Avg,
        ChartAggregate::Minimum => Aggregate::Min,
        ChartAggregate::Maximum => Aggregate::Max,
        ChartAggregate::Count => Aggregate::Count,
    };
    chart.sort = match spec.order {
        ChartOrder::Source => Sort::default(),
        ChartOrder::CategoryAscending => Sort {
            by: SortBy::Category,
            descending: false,
        },
        ChartOrder::ValueDescending => Sort {
            by: SortBy::Value,
            descending: true,
        },
    };
    chart.top_n = Some(TopN {
        n: spec.top_n,
        other: false,
    });
    // A tile holds one statement, so its result is always the first.
    let alone = ResultChartSpec {
        result_set_index: 0,
        ..spec.clone()
    };
    TileView::Chart {
        chart,
        grid_directive: Some(alone.directive()),
    }
}

/// A board chart as the results grid draws it. `None` when the grid cannot.
pub fn grid_spec(chart: &ChartSpec, grid_directive: Option<&str>) -> Option<ResultChartSpec> {
    if let Some(spec) = grid_directive
        .and_then(chart_comment_body)
        .and_then(|body| parse_chart_body(body).ok())
    {
        return Some(spec);
    }
    if chart.series.is_some() || chart.date_grain.is_some() {
        return None;
    }
    let defaults = ChartConfig::default();
    Some(ResultChartSpec {
        kind: grid_kind(chart.kind)?,
        label_name: chart.x.as_ref().map(|x| x.column.clone()),
        value_names: chart.y.iter().map(|y| y.column.clone()).collect(),
        aggregate: grid_aggregate(chart.aggregate)?,
        order: match chart.sort.by {
            SortBy::Natural => ChartOrder::Source,
            SortBy::Category => ChartOrder::CategoryAscending,
            SortBy::Value => ChartOrder::ValueDescending,
        },
        top_n: chart.top_n.map_or(defaults.top_n, |top| top.n.max(1)),
        navigate_on_click: defaults.navigate_on_click,
        result_set_index: 0,
    })
}

// ── The charts of every board ──────────────────────────────────────────────

/// The engine of a saved connection.
type EngineOf = fn(Uuid) -> Option<DatabaseType>;

fn saved_engine(connection: Uuid) -> Option<DatabaseType> {
    crate::connection::ConnectionStore::global()
        .get(connection)
        .map(|profile| profile.database_type)
}

/// The chart tiles of the boards, for the Server Dashboard.
pub struct SavedChartStore {
    boards: BoardStore,
    engine_of: EngineOf,
    /// Why the charts of the old library are not here yet.
    not_moved: Option<String>,
}

impl SavedChartStore {
    pub fn default_store() -> Self {
        // A failure shows through `load_error`.
        let not_moved = move_old_charts().err();
        Self {
            not_moved,
            boards: BoardStore::default_location(),
            engine_of: saved_engine,
        }
    }

    /// When the boards file was last written.
    pub fn changed_at() -> Option<std::time::SystemTime> {
        std::fs::metadata(BoardStore::default_location().path())
            .and_then(|meta| meta.modified())
            .ok()
    }

    /// Every chart the grid can draw and that needs no filter value, newest
    /// first. Boards that cannot be read list as none.
    pub fn list(&self) -> Vec<SavedChart> {
        let mut charts: Vec<SavedChart> = self
            .boards
            .list()
            .unwrap_or_default()
            .iter()
            .flat_map(|board| self.charts_of(board))
            .collect();
        charts.sort_by_key(|chart| std::cmp::Reverse(chart.created_unix_ms));
        charts
    }

    fn charts_of(&self, board: &Board) -> Vec<SavedChart> {
        let engine = board.connection_id.and_then(self.engine_of);
        board
            .tiles
            .iter()
            .filter_map(|tile| {
                let TileView::Chart {
                    chart,
                    grid_directive,
                } = &tile.view
                else {
                    return None;
                };
                // The Server Dashboard has no filters to fill in.
                if !board.parameters.is_empty()
                    && !engine.is_some_and(|engine| {
                        params::uses(engine, &tile.sql, &board.parameters).is_empty()
                    })
                {
                    return None;
                }
                Some(SavedChart {
                    id: tile.id.to_string(),
                    name: tile.title.clone(),
                    created_unix_ms: tile.created_at.timestamp_millis(),
                    updated_unix_ms: board.updated_at.timestamp_millis(),
                    connection_id: board.connection_id.map(|id| id.to_string()),
                    connection_name: board.connection_name.clone(),
                    database: tile.database.clone(),
                    sql: tile.sql.clone(),
                    chart_directive: grid_spec(chart, grid_directive.as_deref())?.directive(),
                    refresh_secs: tile.refresh_secs,
                    last_run_unix_ms: tile.last_read_at.map(|at| at.timestamp_millis()),
                })
            })
            .collect()
    }

    /// Why the charts cannot be read, so that is not mistaken for no charts.
    pub fn load_error(&self) -> Option<String> {
        self.not_moved
            .clone()
            .or_else(|| self.boards.list().err().map(said))
    }

    /// The ids of all tiles, also of those [`Self::list`] leaves out. An error
    /// when some may be missing: a pin must not be dropped for that.
    pub fn ids(&self) -> Result<Vec<String>, String> {
        if let Some(why) = &self.not_moved {
            return Err(why.clone());
        }
        let boards = self.boards.list().map_err(said)?;
        Ok(boards
            .iter()
            .flat_map(|board| &board.tiles)
            .map(|tile| tile.id.to_string())
            .collect())
    }

    fn board_of(&self, chart: &str) -> Result<(Uuid, Uuid), String> {
        let missing = || crate::localization::text("results.saved_charts.refresh_not_found_error");
        let tile = Uuid::parse_str(chart).map_err(|_| missing())?;
        self.boards
            .list()
            .map_err(said)?
            .iter()
            .find(|board| board.tile(tile).is_some())
            .map(|board| (board.id, tile))
            .ok_or_else(missing)
    }

    /// Change how often a chart reads by itself, on its board too.
    pub fn set_refresh(&self, id: &str, refresh_secs: Option<u64>) -> Result<(), String> {
        let (board, tile) = self.board_of(id)?;
        self.boards
            .change(board, |board| {
                let tile = board
                    .tiles
                    .iter_mut()
                    .find(|t| t.id == tile)
                    .ok_or(BoardError::NoTile)?;
                tile.refresh_secs = refresh_secs;
                Ok(())
            })
            .map(|_| ())
            .map_err(said)
    }

    /// Record that the chart's query ran. Best effort: a chart deleted while
    /// its query ran is not an error.
    pub fn touch_last_run(&self, id: &str, unix_ms: i64) {
        if let (Ok((board, tile)), Some(at)) = (
            self.board_of(id),
            DateTime::<Utc>::from_timestamp_millis(unix_ms),
        ) {
            let _ = self.boards.note_reads(board, &[(tile, at)]);
        }
    }
}

fn said(error: BoardError) -> String {
    crate::localization::message(error.message())
}

// ── Moving the old library into boards ─────────────────────────────────────

/// The library before boards, as it was written.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct OldLibrary {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    charts: Vec<SavedChart>,
}

/// Put the charts of the old library on boards, each once. The old file stays
/// as it is, so an older version of the app still finds its charts, and a
/// chart made there later is taken at the next start.
pub fn move_old_charts() -> Result<(), String> {
    static MOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering;
    // A test must not move the charts of the person who runs it.
    if cfg!(test) || MOVED.load(Ordering::Relaxed) {
        return Ok(());
    }
    move_charts(
        &crate::query_history::data_file(STORE_FILE_NAME),
        &BoardStore::default_location(),
        &crate::localization::text("workbench.boards.moved_charts_name"),
        saved_engine,
    )?;
    MOVED.store(true, Ordering::Relaxed);
    Ok(())
}

fn move_charts(
    old: &Path,
    boards: &BoardStore,
    name: &str,
    engine_of: EngineOf,
) -> Result<(), String> {
    let done_before = boards.has_imported(STORE_FILE_NAME, &[]).map_err(said)?;
    let library: OldLibrary = match crate::fs_safe::load_json_store(old) {
        // Nothing to move, and nothing to write down: an older version may
        // still make one.
        crate::fs_safe::StoreLoad::Missing => return Ok(()),
        crate::fs_safe::StoreLoad::Loaded(library) => library,
        // Its charts are on boards already.
        crate::fs_safe::StoreLoad::Corrupt { .. } if done_before => return Ok(()),
        crate::fs_safe::StoreLoad::Corrupt { error } => {
            return Err(crate::localization::message(error));
        }
    };
    if library.version > STORE_VERSION {
        if done_before {
            return Ok(());
        }
        return Err(crate::localization::format(
            "results.saved_charts.library_newer_version_error",
            &[
                ("file_version", library.version),
                ("supported_version", STORE_VERSION),
            ],
        ));
    }
    let ids: Vec<Uuid> = library.charts.iter().map(|c| tile_id(&c.id)).collect();
    if boards.has_imported(STORE_FILE_NAME, &ids).map_err(said)? {
        return Ok(());
    }
    boards
        .import(STORE_FILE_NAME, boards_of(library.charts, name, engine_of))
        .map(|_| ())
        .map_err(said)
}

/// One board per connection, its charts newest first.
fn boards_of(mut charts: Vec<SavedChart>, name: &str, engine_of: EngineOf) -> Vec<Board> {
    charts.sort_by_key(|chart| std::cmp::Reverse(chart.created_unix_ms));
    let mut boards: Vec<Board> = Vec::new();
    for chart in charts {
        let connection = chart
            .connection_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok());
        let at = boards
            .iter()
            .position(|b| b.connection_id == connection && b.tiles.len() < MAX_TILES)
            .unwrap_or_else(|| {
                boards.push(Board::new(name, connection, &chart.connection_name));
                boards.len() - 1
            });
        boards[at]
            .tiles
            .push(tile_of(chart, connection.and_then(engine_of)));
    }
    boards
}

/// The id a chart had, or for text that is none always the same one, so the
/// chart is not taken twice.
fn tile_id(chart: &str) -> Uuid {
    Uuid::parse_str(chart).unwrap_or_else(|_| Uuid::new_v5(&Uuid::NAMESPACE_OID, chart.as_bytes()))
}

/// The chart as a tile under the id it had, which Server Dashboard pins name.
/// Text that cannot be a tile's statement is kept as it is: its read is then
/// refused with the reason, and nothing the person saved is dropped.
fn tile_of(chart: SavedChart, engine: Option<DatabaseType>) -> Tile {
    let moment = |ms: i64| DateTime::<Utc>::from_timestamp_millis(ms);
    let spec = chart.spec();
    let slot = spec.as_ref().map_or(0, |spec| spec.result_set_index);
    let sql = engine
        .and_then(|engine| statement_of_result(&chart.sql, slot, engine).ok())
        .unwrap_or(chart.sql);
    let title: String = chart
        .name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    Tile {
        id: tile_id(&chart.id),
        title,
        sql,
        database: chart.database.filter(|d| !d.is_empty()),
        view: tile_view(&spec.unwrap_or_else(|| ResultChartSpec {
            kind: ChartConfig::default().kind,
            label_name: None,
            value_names: Vec::new(),
            aggregate: ChartConfig::default().aggregate,
            order: ChartConfig::default().order,
            top_n: ChartConfig::default().top_n,
            navigate_on_click: ChartConfig::default().navigate_on_click,
            result_set_index: 0,
        })),
        wide: false,
        refresh_secs: chart.refresh_secs,
        created_at: moment(chart.created_unix_ms).unwrap_or_else(Utc::now),
        last_read_at: chart.last_run_unix_ms.and_then(moment),
    }
}

/// Per-connection pin list for server-dashboard widgets: which saved charts
/// sit on a connection's Server Dashboard, in display order. Keyed by the
/// connection profile's stable UUID as text; a chart id appears at most once
/// per connection. Same on-disk contract as the chart library: a missing file
/// is an empty list, a corrupt or too-new file is an error that refuses
/// mutation rather than being clobbered.
pub struct WidgetPinStore {
    path: PathBuf,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct WidgetPinsFile {
    #[serde(default)]
    version: u32,
    /// Connection profile id (UUID as text) → ordered pinned chart ids.
    #[serde(default)]
    pins: std::collections::BTreeMap<String, Vec<String>>,
}

impl WidgetPinStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The app's pin list under the SQLLY data directory.
    pub fn default_store() -> Self {
        Self::new(crate::query_history::data_file(WIDGET_PINS_FILE_NAME))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn load(&self) -> Result<std::collections::BTreeMap<String, Vec<String>>, String> {
        let file: WidgetPinsFile = match crate::fs_safe::load_json_store(&self.path) {
            crate::fs_safe::StoreLoad::Missing => return Ok(std::collections::BTreeMap::new()),
            crate::fs_safe::StoreLoad::Loaded(file) => file,
            crate::fs_safe::StoreLoad::Corrupt { error } => {
                return Err(crate::localization::message(error));
            }
        };
        if file.version > STORE_VERSION {
            return Err(crate::localization::format(
                "results.saved_charts.widget_pins_newer_version_error",
                &[
                    ("file_version", &file.version.to_string()),
                    ("supported_version", &STORE_VERSION.to_string()),
                ],
            ));
        }
        Ok(file.pins)
    }

    fn write(&self, pins: std::collections::BTreeMap<String, Vec<String>>) -> Result<(), String> {
        let file = WidgetPinsFile {
            version: STORE_VERSION,
            pins,
        };
        let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        crate::fs_safe::write_atomic(&self.path, text.as_bytes()).map_err(|e| e.to_string())
    }

    /// The pinned chart ids for one connection, in display order. A corrupt
    /// file lists as empty without rewriting it (see `load_error`).
    pub fn pins_for(&self, connection_id: &str) -> Vec<String> {
        self.load()
            .unwrap_or_default()
            .get(connection_id)
            .cloned()
            .unwrap_or_default()
    }

    /// The store's load error, if any (surfaced so a corrupt or too-new file
    /// is not mistaken for "nothing pinned").
    pub fn load_error(&self) -> Option<String> {
        self.load().err()
    }

    /// Pin a chart to a connection's dashboard. Idempotent: an already-pinned
    /// chart keeps its position.
    pub fn pin(&self, connection_id: &str, chart_id: &str) -> Result<(), String> {
        let mut pins = self.load()?;
        let list = pins.entry(connection_id.to_string()).or_default();
        if !list.iter().any(|id| id == chart_id) {
            list.push(chart_id.to_string());
        }
        self.write(pins)
    }

    /// Remove a chart from a connection's dashboard. Removing a chart that is
    /// not pinned is not an error.
    pub fn unpin(&self, connection_id: &str, chart_id: &str) -> Result<(), String> {
        let mut pins = self.load()?;
        if let Some(list) = pins.get_mut(connection_id) {
            list.retain(|id| id != chart_id);
            if list.is_empty() {
                pins.remove(connection_id);
            }
        }
        self.write(pins)
    }

    /// Move a pinned chart one slot earlier or later in display order.
    /// Out-of-range moves (already first/last, not pinned) are no-ops.
    pub fn move_pin(
        &self,
        connection_id: &str,
        chart_id: &str,
        earlier: bool,
    ) -> Result<(), String> {
        let mut pins = self.load()?;
        if let Some(list) = pins.get_mut(connection_id)
            && let Some(index) = list.iter().position(|id| id == chart_id)
        {
            let swap_with = if earlier {
                index.checked_sub(1)
            } else {
                (index + 1 < list.len()).then_some(index + 1)
            };
            if let Some(other) = swap_with {
                list.swap(index, other);
            }
        }
        self.write(pins)
    }

    /// Drop pins that name charts no longer in `live_chart_ids` (a chart
    /// deleted from the library must not haunt the dashboard forever).
    /// Returns the surviving ordered list for the connection.
    pub fn prune(&self, connection_id: &str, live_chart_ids: &[String]) -> Vec<String> {
        let Ok(mut pins) = self.load() else {
            return Vec::new();
        };
        let Some(list) = pins.get_mut(connection_id) else {
            return Vec::new();
        };
        let before = list.len();
        list.retain(|id| live_chart_ids.iter().any(|live| live == id));
        let surviving = list.clone();
        if list.is_empty() {
            pins.remove(connection_id);
        }
        if surviving.len() != before {
            // Best effort: if the cleanup cannot be written, the stale pins
            // stay on disk and are filtered out again on the next load (the
            // resolved list never shows them either way).
            let _ = self.write(pins);
        }
        surviving
    }
}

#[cfg(test)]
mod widget_pin_tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, WidgetPinStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = WidgetPinStore::new(dir.path().join("nested").join(WIDGET_PINS_FILE_NAME));
        (dir, store)
    }

    #[test]
    fn pins_round_trip_per_connection() {
        let (_dir, store) = temp_store();
        store.pin("conn-a", "chart-1").unwrap();
        store.pin("conn-a", "chart-2").unwrap();
        store.pin("conn-b", "chart-9").unwrap();
        // A fresh store over the same file sees the same pins: persistence.
        let reread = WidgetPinStore::new(store.path().to_path_buf());
        assert_eq!(reread.pins_for("conn-a"), vec!["chart-1", "chart-2"]);
        assert_eq!(reread.pins_for("conn-b"), vec!["chart-9"]);
        assert!(reread.pins_for("conn-c").is_empty());
    }

    #[test]
    fn pin_is_idempotent_and_unpin_tolerates_absence() {
        let (_dir, store) = temp_store();
        store.pin("conn-a", "chart-1").unwrap();
        store.pin("conn-a", "chart-1").unwrap();
        assert_eq!(store.pins_for("conn-a"), vec!["chart-1"]);
        store.unpin("conn-a", "not-pinned").unwrap();
        assert_eq!(store.pins_for("conn-a"), vec!["chart-1"]);
        store.unpin("conn-a", "chart-1").unwrap();
        assert!(store.pins_for("conn-a").is_empty());
        // The empty connection key is dropped rather than left as `"conn-a": []`.
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(!text.contains("conn-a"));
    }

    #[test]
    fn move_pin_swaps_with_neighbor_and_clamps_at_edges() {
        let (_dir, store) = temp_store();
        for id in ["a", "b", "c"] {
            store.pin("conn", id).unwrap();
        }
        store.move_pin("conn", "b", true).unwrap();
        assert_eq!(store.pins_for("conn"), vec!["b", "a", "c"]);
        store.move_pin("conn", "b", true).unwrap();
        assert_eq!(store.pins_for("conn"), vec!["b", "a", "c"], "first stays");
        store.move_pin("conn", "a", false).unwrap();
        store.move_pin("conn", "a", false).unwrap();
        assert_eq!(store.pins_for("conn"), vec!["b", "c", "a"]);
        store.move_pin("conn", "a", false).unwrap();
        assert_eq!(store.pins_for("conn"), vec!["b", "c", "a"], "last stays");
        store.move_pin("conn", "missing", true).unwrap();
        assert_eq!(store.pins_for("conn"), vec!["b", "c", "a"]);
    }

    #[test]
    fn prune_drops_deleted_charts_and_keeps_order() {
        let (_dir, store) = temp_store();
        for id in ["a", "b", "c"] {
            store.pin("conn", id).unwrap();
        }
        let live = vec!["c".to_string(), "a".to_string()];
        let surviving = store.prune("conn", &live);
        assert_eq!(surviving, vec!["a", "c"]);
        assert_eq!(store.pins_for("conn"), vec!["a", "c"]);
        assert!(store.prune("other", &live).is_empty());
    }

    #[test]
    fn corrupt_file_is_refused_without_clobbering() {
        let (_dir, store) = temp_store();
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        let corrupt = "{\"version\":1,\"pins\":{\"conn\":";
        std::fs::write(store.path(), corrupt).unwrap();
        assert!(store.load_error().is_some());
        assert!(store.pins_for("conn").is_empty());
        assert!(store.pin("conn", "x").is_err());
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), corrupt);
    }

    #[test]
    fn newer_format_version_is_refused_without_clobbering() {
        let (_dir, store) = temp_store();
        std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        let text = format!("{{\"version\":{},\"pins\":{{}}}}", STORE_VERSION + 1);
        std::fs::write(store.path(), &text).unwrap();
        assert!(store.load_error().is_some());
        assert!(store.pin("conn", "x").is_err());
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), text);
    }
}

/// Charts that can be pinned to a connection's server dashboard right now:
/// saved against that connection and not already pinned. A chart saved before
/// profiles were tracked (`connection_id: None`) is never pinnable — the pin
/// list is keyed by connection, so an unknown owner could never be resolved
/// back. Pin order comes from the pin list; the candidate list keeps the
/// library's (newest-first) order.
pub fn pinnable_charts(
    charts: &[SavedChart],
    connection_id: &str,
    pinned_ids: &[String],
) -> Vec<SavedChart> {
    charts
        .iter()
        .filter(|chart| chart.connection_id.as_deref() == Some(connection_id))
        .filter(|chart| !pinned_ids.iter().any(|id| id == &chart.id))
        .cloned()
        .collect()
}

/// Resolve an ordered pin list against the library: charts whose ids are
/// pinned, in pin order, skipping pins that name deleted charts.
pub fn resolve_pinned_charts(charts: &[SavedChart], pin_ids: &[String]) -> Vec<SavedChart> {
    pin_ids
        .iter()
        .filter_map(|id| charts.iter().find(|chart| &chart.id == id).cloned())
        .collect()
}

/// Whether a widget's saved SQL may run from a dashboard: exactly the chart
/// dashboard's read-only SELECT rule, so a pinned chart can never modify data
/// from a server dashboard either.
/// `db` is the dashboard connection's engine, so quoting and comments are read
/// the way that engine reads them (a bracket-quoted name on SQL Server is one
/// identifier, not a statement break).
pub fn widget_sql_is_select_only(chart: &SavedChart, db: sqlly_core::DatabaseType) -> bool {
    sqlly_intel::query::safety::classify_select_only_for(db, &chart.sql).select_only
}

#[cfg(test)]
mod widget_pinnable_tests {
    use super::*;

    fn chart(id: &str, connection_id: Option<&str>) -> SavedChart {
        SavedChart {
            id: id.to_string(),
            name: format!("chart {id}"),
            created_unix_ms: 0,
            updated_unix_ms: 0,
            connection_id: connection_id.map(str::to_string),
            connection_name: String::new(),
            database: None,
            sql: "SELECT 1".into(),
            chart_directive: String::new(),
            refresh_secs: None,
            last_run_unix_ms: None,
        }
    }

    #[test]
    fn pinnable_excludes_other_connections_and_already_pinned() {
        let charts = vec![
            chart("a", Some("conn")),
            chart("b", Some("other")),
            chart("c", Some("conn")),
            chart("d", None),
        ];
        let pinned = vec!["c".to_string()];
        let candidates = pinnable_charts(&charts, "conn", &pinned);
        let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["a"], "only un-pinned charts of this connection");
    }

    #[test]
    fn resolve_keeps_pin_order_and_skips_deleted() {
        let charts = vec![chart("a", Some("conn")), chart("b", Some("conn"))];
        let pins = vec!["b".to_string(), "gone".to_string(), "a".to_string()];
        let resolved = resolve_pinned_charts(&charts, &pins);
        let ids: Vec<&str> = resolved.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "a"]);
    }

    #[test]
    fn widget_sql_enforcement_is_the_dashboard_select_rule() {
        let mut c = chart("a", Some("conn"));
        assert!(
            widget_sql_is_select_only(&c, sqlly_core::DatabaseType::Postgres),
            "plain SELECT runs"
        );
        c.sql = "WITH x AS (SELECT 1) SELECT * FROM x".into();
        assert!(
            widget_sql_is_select_only(&c, sqlly_core::DatabaseType::Postgres),
            "CTE SELECT runs"
        );
        c.sql = "DELETE FROM t WHERE id = 1".into();
        assert!(
            !widget_sql_is_select_only(&c, sqlly_core::DatabaseType::Postgres),
            "DELETE refused"
        );
        c.sql = "SELECT 1; DROP TABLE t".into();
        assert!(
            !widget_sql_is_select_only(&c, sqlly_core::DatabaseType::Postgres),
            "smuggled write refused"
        );
        c.sql = "INSERT INTO t VALUES (1)".into();
        assert!(
            !widget_sql_is_select_only(&c, sqlly_core::DatabaseType::Postgres),
            "INSERT refused"
        );
        // Read with the dashboard engine's quoting: on SQL Server a bracketed
        // name holding `;` is one identifier, not a second statement.
        c.sql = "SELECT * FROM [odd]]; DROP TABLE t;--]".into();
        assert!(
            widget_sql_is_select_only(&c, sqlly_core::DatabaseType::SqlServer),
            "bracket-quoted name is one identifier on SQL Server"
        );
        assert!(
            !widget_sql_is_select_only(&c, sqlly_core::DatabaseType::Postgres),
            "the same text is two statements where [ ] is not a quote"
        );
    }
}

/// Drop a leading `-- sqlly view:` line (the first non-empty line only —
/// that is the only place the parser honours it).
fn strip_leading_view_directive(sql: &str) -> String {
    let mut lines: Vec<&str> = sql.lines().collect();
    if let Some(index) = lines.iter().position(|line| !line.trim().is_empty())
        && matches!(
            crate::sqlly_directive::classify(lines[index].trim()),
            Some(crate::sqlly_directive::Directive::View { .. })
        )
    {
        lines.remove(index);
    }
    let mut joined = lines.join("\n");
    if sql.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

/// Whether a dashboard tile is due for a timed refresh. Delegates to the
/// per-tab auto-refresh rules: no interval → never; a run in flight or a
/// non-SELECT query → never; otherwise once the interval has elapsed since
/// the previous completion (a tile that never completed refreshes at once).
pub fn tile_refresh_due(
    refresh_secs: Option<u64>,
    in_flight: bool,
    select_only: bool,
    secs_since_last_completion: Option<u64>,
) -> bool {
    use crate::auto_refresh::{TickDecision, TickInput, tick_decision};
    if refresh_secs.is_some() && !in_flight && select_only && secs_since_last_completion.is_none() {
        return true;
    }
    tick_decision(TickInput {
        interval_secs: refresh_secs,
        tab_is_active: true,
        run_in_flight: in_flight,
        mutation_review_pending: false,
        tab_snapshot_only: false,
        last_sql_is_select_only: select_only,
        secs_since_last_completion,
    }) == TickDecision::Refresh
}

/// Relative age label for "last run" stamps.
pub fn relative_age(then_unix_ms: i64, now_unix_ms: i64) -> String {
    let seconds = (now_unix_ms - then_unix_ms).max(0) / 1000;
    match seconds {
        0..=59 => crate::localization::text("results.saved_charts.age_just_now"),
        60..=3_599 => crate::localization::format(
            "results.saved_charts.age_minutes",
            &[("minutes", &(seconds / 60).to_string())],
        ),
        3_600..=86_399 => crate::localization::format(
            "results.saved_charts.age_hours",
            &[("hours", &(seconds / 3_600).to_string())],
        ),
        _ => crate::localization::format(
            "results.saved_charts.age_days",
            &[("days", &(seconds / 86_400).to_string())],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ResultChartSpec {
        ResultChartSpec {
            kind: sqlly_datatable::ChartKind::Line,
            label_name: Some("Month".into()),
            value_names: vec!["Sales".into(), "Profit".into()],
            aggregate: ChartAggregate::Sum,
            order: ChartOrder::ValueDescending,
            top_n: 12,
            navigate_on_click: false,
            result_set_index: 0,
        }
    }

    fn old_chart(n: u128, connection: Option<Uuid>, sql: &str) -> SavedChart {
        SavedChart {
            id: Uuid::from_u128(n).to_string(),
            name: format!("Chart {n}"),
            created_unix_ms: n as i64 * 1_000,
            updated_unix_ms: n as i64 * 1_000,
            connection_id: connection.map(|id| id.to_string()),
            connection_name: "Prod (RO)".into(),
            database: Some("sales".into()),
            sql: sql.into(),
            chart_directive: spec().directive(),
            refresh_secs: Some(60),
            last_run_unix_ms: Some(5_000),
        }
    }

    fn postgres(_: Uuid) -> Option<DatabaseType> {
        Some(DatabaseType::Postgres)
    }

    fn unknown(_: Uuid) -> Option<DatabaseType> {
        None
    }

    struct Moved {
        _dir: tempfile::TempDir,
        old: PathBuf,
        store: SavedChartStore,
    }

    fn moved(charts: Vec<SavedChart>, engine_of: EngineOf) -> Moved {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(STORE_FILE_NAME);
        let library = OldLibrary {
            version: STORE_VERSION,
            charts,
        };
        std::fs::write(&old, serde_json::to_vec(&library).unwrap()).unwrap();
        let boards = BoardStore::new(dir.path().join("boards.json"));
        move_charts(&old, &boards, "Saved charts", engine_of).unwrap();
        Moved {
            _dir: dir,
            old,
            store: SavedChartStore {
                boards,
                engine_of,
                not_moved: None,
            },
        }
    }

    #[test]
    fn old_charts_move_once_with_ids_intervals_and_layout() {
        let (one, two) = (Uuid::from_u128(100), Uuid::from_u128(200));
        let charts = vec![
            old_chart(1, Some(one), "select 1"),
            old_chart(2, Some(two), "select 2"),
            old_chart(3, Some(one), "select 3"),
            old_chart(4, None, "select 4"),
        ];
        let m = moved(charts.clone(), postgres);
        let before = std::fs::read(&m.old).unwrap();
        let boards = m.store.boards.list().unwrap();
        assert_eq!(boards.len(), 3, "one per connection, one without");
        for chart in &charts {
            let found = m
                .store
                .list()
                .into_iter()
                .find(|c| c.id == chart.id)
                .expect("no chart is lost");
            assert_eq!(found.name, chart.name);
            assert_eq!(found.sql, chart.sql);
            assert_eq!(found.connection_id, chart.connection_id);
            assert_eq!(found.database, chart.database);
            assert_eq!(found.refresh_secs, chart.refresh_secs);
            assert_eq!(found.last_run_unix_ms, chart.last_run_unix_ms);
            assert_eq!(found.spec(), Some(spec()));
        }
        // Deleting a moved chart must not bring it back at the next start.
        let board = boards
            .iter()
            .find(|b| b.connection_id == Some(two))
            .unwrap();
        m.store.boards.delete(board.id).unwrap();
        move_charts(&m.old, &m.store.boards, "Saved charts", postgres).unwrap();
        assert_eq!(m.store.list().len(), 3);
        assert_eq!(std::fs::read(&m.old).unwrap(), before);
    }

    #[test]
    fn a_chart_an_older_version_adds_later_is_moved_too() {
        let connection = Some(Uuid::from_u128(1));
        let mut odd = old_chart(1, connection, "select 1");
        odd.id = "not-a-uuid".into();
        let m = moved(vec![odd.clone()], postgres);
        let again = |charts: Vec<SavedChart>| {
            let library = OldLibrary {
                version: STORE_VERSION,
                charts,
            };
            std::fs::write(&m.old, serde_json::to_vec(&library).unwrap()).unwrap();
            move_charts(&m.old, &m.store.boards, "Saved charts", postgres).unwrap();
            m.store.list().len()
        };
        assert_eq!(again(vec![odd.clone()]), 1, "not doubled");
        let later = old_chart(2, connection, "select 2");
        assert_eq!(again(vec![odd.clone(), later.clone()]), 2);
        assert_eq!(again(vec![odd, later]), 2);
        // Damage after the move loses nothing and is no error.
        std::fs::write(&m.old, "{").unwrap();
        move_charts(&m.old, &m.store.boards, "Saved charts", postgres).unwrap();
    }

    #[test]
    fn a_chart_of_a_script_keeps_its_own_statement() {
        let connection = Some(Uuid::from_u128(1));
        let mut second = old_chart(1, connection, "select 1; select 2 as b");
        second.chart_directive = ResultChartSpec {
            result_set_index: 1,
            ..spec()
        }
        .directive();
        let m = moved(vec![second], postgres);
        let chart = m.store.list().remove(0);
        assert_eq!(chart.sql, "select 2 as b");
        assert_eq!(chart.spec().unwrap().result_set_index, 0);
    }

    #[test]
    fn text_that_cannot_be_pinned_today_is_kept_as_it_was() {
        let connection = Some(Uuid::from_u128(1));
        let writes = "delete from t; select 1";
        let m = moved(vec![old_chart(1, connection, writes)], postgres);
        assert_eq!(m.store.list()[0].sql, writes);
        let m = moved(vec![old_chart(1, connection, writes)], unknown);
        assert_eq!(m.store.list()[0].sql, writes);
    }

    #[test]
    fn a_damaged_or_newer_library_is_reported_and_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(STORE_FILE_NAME);
        let boards = BoardStore::new(dir.path().join("boards.json"));
        let newer = format!("{{\"version\":{},\"charts\":[]}}", STORE_VERSION + 1);
        for text in ["{\"version\":1,\"charts\":[{\"id\":", newer.as_str()] {
            std::fs::write(&old, text).unwrap();
            assert!(move_charts(&old, &boards, "Saved charts", postgres).is_err());
            assert!(!boards.has_imported(STORE_FILE_NAME, &[]).unwrap());
            assert_eq!(std::fs::read_to_string(&old).unwrap(), text);
        }
        std::fs::remove_file(&old).unwrap();
        move_charts(&old, &boards, "Saved charts", postgres).unwrap();
        assert!(boards.list().unwrap().is_empty());
    }

    #[test]
    fn a_chart_with_a_filter_is_not_offered_to_the_server_dashboard() {
        let dir = tempfile::tempdir().unwrap();
        let boards = BoardStore::new(dir.path().join("boards.json"));
        let engine = DatabaseType::Postgres;
        let mut board = Board::new("b", Some(Uuid::from_u128(1)), "c");
        for (title, sql) in [("plain", "select 1"), ("asks", "select 1 where 1 = $n")] {
            let tile = Tile::new(title, sql, engine, tile_view(&spec())).unwrap();
            board.pin(tile, engine).unwrap();
        }
        boards.add(board).unwrap();
        let names = |engine_of: EngineOf| -> Vec<String> {
            let store = SavedChartStore {
                boards: boards.clone(),
                engine_of,
                not_moved: None,
            };
            store.list().into_iter().map(|c| c.name).collect()
        };
        assert_eq!(names(postgres), ["plain"]);
        // Not offered is not deleted: its pin stays.
        let mut store = SavedChartStore {
            boards: boards.clone(),
            engine_of: postgres,
            not_moved: None,
        };
        assert_eq!(store.ids().unwrap().len(), 2);
        store.not_moved = Some("locked".into());
        assert!(store.ids().is_err() && store.load_error().is_some());
        assert!(names(unknown).is_empty(), "not known to be free of filters");
    }

    #[test]
    fn an_interval_set_on_a_widget_is_the_tiles_own() {
        let m = moved(
            vec![old_chart(1, Some(Uuid::from_u128(9)), "select 1")],
            postgres,
        );
        let id = Uuid::from_u128(1).to_string();
        m.store.set_refresh(&id, Some(300)).unwrap();
        m.store.touch_last_run(&id, 9_000);
        let tile = m.store.boards.list().unwrap()[0].tiles[0].clone();
        assert_eq!(tile.refresh_secs, Some(300));
        assert_eq!(tile.last_read_at.unwrap().timestamp_millis(), 9_000);
        assert!(m.store.set_refresh("gone", None).is_err());
        m.store.touch_last_run("gone", 1);
    }

    #[test]
    fn a_board_chart_goes_to_the_grid_only_when_it_can_draw_it() {
        let mut chart = ChartSpec::new(ChartKind::Bar).x("a").y("b");
        let grid = grid_spec(&chart, None).unwrap();
        assert_eq!(grid.label_name.as_deref(), Some("a"));
        assert_eq!(grid.value_names, ["b"]);
        chart.series = Some(Encoding::new("c"));
        assert_eq!(grid_spec(&chart, None), None);
        assert_eq!(grid_spec(&ChartSpec::new(ChartKind::Funnel), None), None);
    }

    #[test]
    fn chart_sql_leads_with_view_chart_and_replaces_old_directives() {
        let sql = chart_sql(
            "\n-- sqlly view: pivot\n-- sqlly chart: kind:bar\nSELECT 1;\n",
            &spec(),
        );
        assert!(!sql.contains("view: pivot"));
        assert!(!sql.contains("kind:bar"));
        let hints = crate::result_pivot::parse_view_hints(&sql);
        assert_eq!(
            hints.default_view,
            crate::result_pivot::ResultViewKind::Chart
        );
        assert_eq!(hints.chart, Some(spec()));
    }

    #[test]
    fn refresh_choices_cycle_and_label() {
        assert_eq!(refresh_label(None), "Manual refresh");
        assert_eq!(refresh_label(Some(30)), "Every 30s");
        assert_eq!(refresh_label(Some(60)), "Every 1 min");
        assert_eq!(refresh_label(Some(900)), "Every 15 min");
        assert_eq!(next_refresh_choice(None), Some(30));
        assert_eq!(next_refresh_choice(Some(900)), None);
        assert_eq!(next_refresh_choice(Some(7)), Some(30), "unknown restarts");
    }

    #[test]
    fn tile_refresh_rules() {
        assert!(!tile_refresh_due(None, false, true, Some(1_000)), "manual");
        assert!(
            tile_refresh_due(Some(30), false, true, None),
            "never completed → run now"
        );
        assert!(!tile_refresh_due(Some(30), true, true, None), "in flight");
        assert!(
            !tile_refresh_due(Some(30), false, false, None),
            "not SELECT"
        );
        assert!(!tile_refresh_due(Some(30), false, true, Some(29)));
        assert!(tile_refresh_due(Some(30), false, true, Some(30)));
    }

    #[test]
    fn relative_age_buckets() {
        assert_eq!(relative_age(0, 30_000), "just now");
        assert_eq!(relative_age(0, 5 * 60_000), "5 min ago");
        assert_eq!(relative_age(0, 3 * 3_600_000), "3 h ago");
        assert_eq!(relative_age(0, 2 * 86_400_000), "2 d ago");
        assert_eq!(relative_age(10_000, 0), "just now");
    }
}
