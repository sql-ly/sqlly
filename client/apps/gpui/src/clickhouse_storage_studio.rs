//! ClickHouse Storage & Benchmark Studio GPUI pane — read-only inspection of
//! MergeTree partitions, active parts, background merges, asynchronous
//! mutations, per-column compression ratios + codec advisor, and interleaved
//! A/B read-only query benchmarking.
//!
//! Safety contract: every inspection query and A/B benchmark run is strictly
//! read-only. Maintenance actions (`OPTIMIZE`, `DETACH`, `DROP PARTITION`,
//! `KILL MUTATION`, `MODIFY COLUMN ... CODEC(...)`) are never executed
//! automatically; they emit reviewed SQL into an editor tab via
//! [`ToolDialogEvent::ScriptToEditorForProfile`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    AnyElement, Entity, EventEmitter, FocusHandle, IntoElement, Render, Subscription, Window, div,
    prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::Services;
use sqlly_services::admin::clickhouse_benchmark::{
    BenchmarkComparison, BenchmarkConfig, run_query_benchmark,
};
use sqlly_services::admin::clickhouse_health::qualified_clickhouse_table;
use sqlly_services::admin::clickhouse_storage::{
    ActiveMergeRow, ActivePartRow, ColumnCompressionRow, MutationMonitorRow, PartitionOverviewRow,
    advise_column_codec, fetch_active_merges, fetch_active_parts, fetch_column_compression,
    fetch_mutations, fetch_partitions_overview, script_detach_partition, script_drop_partition,
    script_kill_mutation, script_modify_column_codec, script_optimize_partition,
};

use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;
use crate::tool_dialog::{AdminToolLink, ToolDialogContext, ToolDialogEvent, ToolQuerySet};

impl EventEmitter<ToolDialogEvent> for ClickHouseStorageStudioPane {}

const DIALOG_WIDTH: f32 = 1080.0;
const DIALOG_HEIGHT: f32 = 700.0;
const STORAGE_ROW_LIMIT: usize = 500;

/// Active view tab inside ClickHouse Storage Studio (persisted by enum variant,
/// never compared by translated label).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StorageTab {
    #[default]
    Partitions,
    ActiveParts,
    ActiveMerges,
    Mutations,
    ColumnCompression,
    BenchmarkLab,
}

impl StorageTab {
    pub const ALL: [Self; 6] = [
        Self::Partitions,
        Self::ActiveParts,
        Self::ActiveMerges,
        Self::Mutations,
        Self::ColumnCompression,
        Self::BenchmarkLab,
    ];

    fn button_id(self) -> &'static str {
        match self {
            Self::Partitions => "ch-storage-tab-partitions",
            Self::ActiveParts => "ch-storage-tab-parts",
            Self::ActiveMerges => "ch-storage-tab-merges",
            Self::Mutations => "ch-storage-tab-mutations",
            Self::ColumnCompression => "ch-storage-tab-compression",
            Self::BenchmarkLab => "ch-storage-tab-benchmark",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartitionAction {
    Optimize,
    Detach,
    Drop,
}

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn pane_title(connection: &str) -> String {
    let title = crate::localization::text("clickhouse_storage.title");
    let conn = connection.trim();
    if conn.is_empty() {
        title
    } else {
        format!("{title} — {conn}")
    }
}

fn loading_label_text() -> String {
    crate::localization::text("clickhouse_storage.loading_label")
}

fn select_row_hint_text() -> String {
    crate::localization::text("clickhouse_storage.select_row_hint")
}

/// Seed sensible read-only baseline/candidate `SELECT` statements for the
/// Benchmark Lab based on any initial database/table scope.
pub fn default_benchmark_queries(database: Option<&str>, table: Option<&str>) -> (String, String) {
    match table.and_then(non_empty_trimmed) {
        Some(tbl) => {
            let db = database.unwrap_or_default().trim();
            let qualified = qualified_clickhouse_table(db, &tbl);
            (
                format!("SELECT count() FROM {qualified}"),
                format!("SELECT count() FROM {qualified} SETTINGS optimize_read_in_order = 1"),
            )
        }
        None => (
            "SELECT sum(number) AS total FROM numbers(1000000)".to_string(),
            "SELECT toUInt64(1000000 * 999999 / 2) AS total".to_string(),
        ),
    }
}

fn col(name: &str, data_type: &str, nullable: bool) -> ResultColumn {
    ResultColumn {
        name: name.to_string(),
        data_type: data_type.to_string(),
        nullable,
    }
}

fn opt_str_cell(value: &Option<String>) -> CellValue {
    match value {
        Some(s) if !s.is_empty() => CellValue::String(s.clone()),
        _ => CellValue::Null,
    }
}

fn opt_f64_cell(value: Option<f64>) -> CellValue {
    match value {
        Some(v) => CellValue::F64((v * 100.0).round() / 100.0),
        None => CellValue::Null,
    }
}

fn opt_u64_cell(value: Option<u64>) -> CellValue {
    match value {
        Some(v) => CellValue::I64(i64::try_from(v).unwrap_or(i64::MAX)),
        None => CellValue::Null,
    }
}

fn u64_cell(value: u64) -> CellValue {
    CellValue::I64(i64::try_from(value).unwrap_or(i64::MAX))
}

fn f64_cell_2dp(value: f64) -> CellValue {
    CellValue::F64((value * 100.0).round() / 100.0)
}

/// Convert [`PartitionOverviewRow`] rows into a [`ToolQuerySet`] for `SqllyDataTable`.
pub fn build_partitions_query_set(rows: &[PartitionOverviewRow]) -> ToolQuerySet {
    let columns = vec![
        col("database", "varchar", false),
        col("table", "varchar", false),
        col("partition", "varchar", false),
        col("partition_id", "varchar", false),
        col("active_parts", "bigint", false),
        col("rows", "bigint", false),
        col("bytes_on_disk", "bigint", false),
        col("uncompressed_bytes", "bigint", false),
        col("compression_ratio", "double", false),
        col("marks", "bigint", false),
        col("min_time", "varchar", true),
        col("max_time", "varchar", true),
    ];
    let grid_rows = rows
        .iter()
        .map(|r| {
            vec![
                CellValue::String(r.database.clone()),
                CellValue::String(r.table.clone()),
                CellValue::String(r.partition.clone()),
                CellValue::String(r.partition_id.clone()),
                u64_cell(r.active_parts),
                u64_cell(r.rows),
                u64_cell(r.bytes_on_disk),
                u64_cell(r.data_uncompressed_bytes),
                f64_cell_2dp(r.compression_ratio),
                u64_cell(r.marks),
                opt_str_cell(&r.min_time),
                opt_str_cell(&r.max_time),
            ]
        })
        .collect();
    ToolQuerySet {
        columns,
        rows: grid_rows,
    }
}

/// Convert [`ActivePartRow`] rows into a [`ToolQuerySet`] for `SqllyDataTable`.
pub fn build_active_parts_query_set(rows: &[ActivePartRow]) -> ToolQuerySet {
    let columns = vec![
        col("database", "varchar", false),
        col("table", "varchar", false),
        col("name", "varchar", false),
        col("part_type", "varchar", false),
        col("partition_id", "varchar", false),
        col("rows", "bigint", false),
        col("bytes_on_disk", "bigint", false),
        col("uncompressed_bytes", "bigint", false),
        col("marks", "bigint", false),
        col("modification_time", "varchar", false),
        col("disk_name", "varchar", false),
    ];
    let grid_rows = rows
        .iter()
        .map(|r| {
            vec![
                CellValue::String(r.database.clone()),
                CellValue::String(r.table.clone()),
                CellValue::String(r.name.clone()),
                CellValue::String(r.part_type.clone()),
                CellValue::String(r.partition_id.clone()),
                u64_cell(r.rows),
                u64_cell(r.bytes_on_disk),
                u64_cell(r.data_uncompressed_bytes),
                u64_cell(r.marks),
                CellValue::String(r.modification_time.clone()),
                CellValue::String(r.disk_name.clone()),
            ]
        })
        .collect();
    ToolQuerySet {
        columns,
        rows: grid_rows,
    }
}

/// Convert [`ActiveMergeRow`] rows into a [`ToolQuerySet`] for `SqllyDataTable`.
pub fn build_active_merges_query_set(rows: &[ActiveMergeRow]) -> ToolQuerySet {
    let columns = vec![
        col("database", "varchar", false),
        col("table", "varchar", false),
        col("result_part_name", "varchar", false),
        col("elapsed_sec", "double", false),
        col("progress_pct", "double", false),
        col("num_parts", "bigint", false),
        col("compressed_bytes", "bigint", false),
        col("rows_read", "bigint", false),
        col("rows_written", "bigint", false),
        col("memory_usage", "bigint", false),
        col("merge_type", "varchar", false),
        col("merge_algorithm", "varchar", false),
    ];
    let grid_rows = rows
        .iter()
        .map(|r| {
            vec![
                CellValue::String(r.database.clone()),
                CellValue::String(r.table.clone()),
                CellValue::String(r.result_part_name.clone()),
                f64_cell_2dp(r.elapsed),
                f64_cell_2dp(r.progress * 100.0),
                u64_cell(r.num_parts),
                u64_cell(r.total_size_bytes_compressed),
                u64_cell(r.rows_read),
                u64_cell(r.rows_written),
                u64_cell(r.memory_usage),
                CellValue::String(r.merge_type.clone()),
                CellValue::String(r.merge_algorithm.clone()),
            ]
        })
        .collect();
    ToolQuerySet {
        columns,
        rows: grid_rows,
    }
}

/// Convert [`MutationMonitorRow`] rows into a [`ToolQuerySet`] for `SqllyDataTable`.
pub fn build_mutations_query_set(rows: &[MutationMonitorRow]) -> ToolQuerySet {
    let columns = vec![
        col("database", "varchar", false),
        col("table", "varchar", false),
        col("mutation_id", "varchar", false),
        col("is_done", "boolean", false),
        col("parts_to_do", "bigint", false),
        col("create_time", "varchar", false),
        col("command", "varchar", false),
        col("latest_failed_part", "varchar", true),
        col("latest_fail_time", "varchar", true),
        col("latest_fail_reason", "varchar", true),
    ];
    let grid_rows = rows
        .iter()
        .map(|r| {
            vec![
                CellValue::String(r.database.clone()),
                CellValue::String(r.table.clone()),
                CellValue::String(r.mutation_id.clone()),
                CellValue::Bool(r.is_done),
                u64_cell(r.parts_to_do),
                CellValue::String(r.create_time.clone()),
                CellValue::String(r.command.clone()),
                if r.latest_failed_part.is_empty() {
                    CellValue::Null
                } else {
                    CellValue::String(r.latest_failed_part.clone())
                },
                opt_str_cell(&r.latest_fail_time),
                if r.latest_fail_reason.is_empty() {
                    CellValue::Null
                } else {
                    CellValue::String(r.latest_fail_reason.clone())
                },
            ]
        })
        .collect();
    ToolQuerySet {
        columns,
        rows: grid_rows,
    }
}

/// Convert [`ColumnCompressionRow`] rows (running [`advise_column_codec`] if not
/// already populated) into a [`ToolQuerySet`] for `SqllyDataTable`.
pub fn build_compression_query_set(rows: &[ColumnCompressionRow]) -> ToolQuerySet {
    // The advice sits right after the codec it replaces, so it is on screen
    // without scrolling; byte counts, rationale and the (scoped) database follow.
    let columns = vec![
        col("table", "varchar", false),
        col("column", "varchar", false),
        col("column_type", "varchar", false),
        col("current_codec", "varchar", false),
        col("compression_ratio", "double", true),
        col("recommended_codec", "varchar", true),
        col("recommended_type", "varchar", true),
        col("compressed_bytes", "bigint", false),
        col("uncompressed_bytes", "bigint", false),
        col("share_pct", "double", false),
        col("rationale", "varchar", true),
        col("database", "varchar", false),
    ];
    let grid_rows = rows
        .iter()
        .map(|r| {
            let suggestion = r.suggestion.clone().or_else(|| {
                advise_column_codec(
                    &r.column_type,
                    &r.compression_codec,
                    r.compressed_bytes,
                    r.uncompressed_bytes,
                )
            });
            vec![
                CellValue::String(r.table.clone()),
                CellValue::String(r.column.clone()),
                CellValue::String(r.column_type.clone()),
                CellValue::String(r.compression_codec.clone()),
                // Compact parts record no per-column sizes; a 0 ratio would read
                // as "compresses to nothing", so show it as unknown instead.
                if r.compressed_bytes == 0 {
                    CellValue::Null
                } else {
                    f64_cell_2dp(r.compression_ratio)
                },
                match &suggestion {
                    Some(s) => CellValue::String(s.recommended_codec.clone()),
                    None => CellValue::Null,
                },
                match suggestion
                    .as_ref()
                    .and_then(|s| s.recommended_type.as_ref())
                {
                    Some(ty) => CellValue::String(ty.clone()),
                    None => CellValue::Null,
                },
                u64_cell(r.compressed_bytes),
                u64_cell(r.uncompressed_bytes),
                f64_cell_2dp(r.share_of_table_bytes_pct),
                match &suggestion {
                    Some(s) => CellValue::String(s.rationale.clone()),
                    None => CellValue::Null,
                },
                CellValue::String(r.database.clone()),
            ]
        })
        .collect();
    ToolQuerySet {
        columns,
        rows: grid_rows,
    }
}

/// Format the equivalence badge text and boolean match flag for a benchmark run.
pub fn format_benchmark_equivalence(cmp: &BenchmarkComparison) -> (String, bool) {
    if cmp.equivalent_results {
        (
            crate::localization::format(
                "clickhouse_storage.benchmark_equivalent_yes",
                &[("rows", &cmp.a.row_count.to_string())],
            ),
            true,
        )
    } else {
        (
            crate::localization::format(
                "clickhouse_storage.benchmark_equivalent_no",
                &[
                    ("rows_a", &cmp.a.row_count.to_string()),
                    ("rows_b", &cmp.b.row_count.to_string()),
                ],
            ),
            false,
        )
    }
}

/// Convert a [`BenchmarkComparison`] into a 2-row comparison [`ToolQuerySet`].
pub fn build_benchmark_query_set(cmp: &BenchmarkComparison) -> ToolQuerySet {
    let columns = vec![
        col("query", "varchar", false),
        col("runs", "bigint", false),
        col("wall_p50_ms", "double", false),
        col("wall_p95_ms", "double", false),
        col("wall_min_ms", "double", false),
        col("wall_max_ms", "double", false),
        col("server_p50_ms", "double", true),
        col("rows_scanned", "bigint", true),
        col("bytes_scanned", "bigint", true),
        col("peak_memory_bytes", "bigint", true),
        col("row_count", "bigint", false),
        col("speedup", "varchar", false),
    ];

    let speedup_b = cmp.server_speedup_factor.unwrap_or(cmp.wall_speedup_factor);
    let make_row = |s: &sqlly_services::admin::clickhouse_benchmark::BenchmarkSeriesSummary,
                    speedup_text: String| {
        vec![
            CellValue::String(s.label.clone()),
            u64_cell(s.runs as u64),
            f64_cell_2dp(s.wall_p50_ms),
            f64_cell_2dp(s.wall_p95_ms),
            f64_cell_2dp(s.wall_min_ms),
            f64_cell_2dp(s.wall_max_ms),
            opt_f64_cell(s.server_p50_ms),
            opt_u64_cell(s.mean_rows_scanned.map(|v| v.round() as u64)),
            opt_u64_cell(s.mean_bytes_scanned.map(|v| v.round() as u64)),
            opt_u64_cell(s.peak_memory_bytes),
            u64_cell(s.row_count),
            CellValue::String(speedup_text),
        ]
    };

    let rows = vec![
        make_row(&cmp.a, "1.00x".to_string()),
        make_row(&cmp.b, format!("{speedup_b:.2}x")),
    ];
    ToolQuerySet { columns, rows }
}

struct StorageFetchBundle {
    partitions: Result<Vec<PartitionOverviewRow>, String>,
    parts: Result<Vec<ActivePartRow>, String>,
    merges: Result<Vec<ActiveMergeRow>, String>,
    mutations: Result<Vec<MutationMonitorRow>, String>,
    compression: Result<Vec<ColumnCompressionRow>, String>,
}

async fn execute_storage_fetch(
    services: &Services,
    profile: &ConnectionProfile,
    database: Option<String>,
    table: Option<String>,
) -> StorageFetchBundle {
    let q = services.queries.as_ref();
    let db = database.as_deref();
    let tbl = table.as_deref();

    let partitions = fetch_partitions_overview(q, profile, db, tbl, STORAGE_ROW_LIMIT)
        .await
        .map_err(|e| e.to_string());
    let parts = fetch_active_parts(q, profile, db, tbl, STORAGE_ROW_LIMIT)
        .await
        .map_err(|e| e.to_string());
    let merges = fetch_active_merges(q, profile, db, tbl, STORAGE_ROW_LIMIT)
        .await
        .map_err(|e| e.to_string());
    let mutations = fetch_mutations(q, profile, db, tbl, STORAGE_ROW_LIMIT)
        .await
        .map_err(|e| e.to_string());
    let compression = fetch_column_compression(q, profile, db, tbl, STORAGE_ROW_LIMIT)
        .await
        .map_err(|e| e.to_string());

    StorageFetchBundle {
        partitions,
        parts,
        merges,
        mutations,
        compression,
    }
}

async fn run_storage_fetch_on_background(
    services: Services,
    profile: ConnectionProfile,
    database: Option<String>,
    table: Option<String>,
) -> Option<StorageFetchBundle> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(
            crate::tokio_handle()
                .block_on(execute_storage_fetch(&services, &profile, database, table)),
        )
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::tokio_handle()
            .spawn(async move { execute_storage_fetch(&services, &profile, database, table).await })
            .await
            .ok()
    }
}

async fn run_benchmark_on_background(
    services: Services,
    profile: ConnectionProfile,
    sql_a: String,
    sql_b: String,
    config: BenchmarkConfig,
    cancel: Arc<AtomicBool>,
) -> Option<Result<BenchmarkComparison, String>> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(crate::tokio_handle().block_on(async move {
            run_query_benchmark(
                services.queries.as_ref(),
                &profile,
                "A",
                &sql_a,
                "B",
                &sql_b,
                &config,
                Some(cancel.as_ref()),
            )
            .await
            .map_err(|e| e.to_string())
        }))
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::tokio_handle()
            .spawn(async move {
                run_query_benchmark(
                    services.queries.as_ref(),
                    &profile,
                    "A",
                    &sql_a,
                    "B",
                    &sql_b,
                    &config,
                    Some(cancel.as_ref()),
                )
                .await
                .map_err(|e| e.to_string())
            })
            .await
            .ok()
    }
}

pub struct ClickHouseStorageStudioPane {
    context: ToolDialogContext,

    database_value: String,
    database_input: Option<Entity<InputState>>,
    database_sync_pending: bool,

    table_value: String,
    table_input: Option<Entity<InputState>>,
    table_sync_pending: bool,

    benchmark_sql_a_value: String,
    benchmark_a_input: Option<Entity<TextareaState>>,
    benchmark_a_sync_pending: bool,

    benchmark_sql_b_value: String,
    benchmark_b_input: Option<Entity<TextareaState>>,
    benchmark_b_sync_pending: bool,
    /// Both statements as proposed or last run.
    benchmark_saved: (String, String),

    suppress_input_echo: bool,
    _input_subscriptions: Vec<Subscription>,

    active_tab: StorageTab,
    loading: bool,
    refresh_generation: u64,

    partitions: Vec<PartitionOverviewRow>,
    partitions_grid: Option<Entity<SqllyDataTable>>,
    partitions_error: Option<String>,

    parts: Vec<ActivePartRow>,
    parts_grid: Option<Entity<SqllyDataTable>>,
    parts_error: Option<String>,

    merges: Vec<ActiveMergeRow>,
    merges_grid: Option<Entity<SqllyDataTable>>,
    merges_error: Option<String>,

    mutations: Vec<MutationMonitorRow>,
    mutations_grid: Option<Entity<SqllyDataTable>>,
    mutations_error: Option<String>,

    compression: Vec<ColumnCompressionRow>,
    compression_grid: Option<Entity<SqllyDataTable>>,
    compression_error: Option<String>,

    action_hint: Option<String>,

    benchmark_running: bool,
    benchmark_cancel: Option<Arc<AtomicBool>>,
    benchmark_generation: u64,
    benchmark_result: Option<BenchmarkComparison>,
    benchmark_grid: Option<Entity<SqllyDataTable>>,
    benchmark_error: Option<String>,

    focus_handle: FocusHandle,
    frame: DialogFrame,
    windowed: bool,
}

impl ClickHouseStorageStudioPane {
    pub fn new(
        context: ToolDialogContext,
        initial_database: Option<String>,
        initial_table: Option<String>,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let database_value = initial_database
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_default();
        let table_value = initial_table
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_default();
        let (benchmark_sql_a_value, benchmark_sql_b_value) = default_benchmark_queries(
            non_empty_trimmed(&database_value).as_deref(),
            non_empty_trimmed(&table_value).as_deref(),
        );

        let mut this = Self {
            context,
            benchmark_saved: (benchmark_sql_a_value.clone(), benchmark_sql_b_value.clone()),
            database_value,
            database_input: None,
            database_sync_pending: false,
            table_value,
            table_input: None,
            table_sync_pending: false,
            benchmark_sql_a_value,
            benchmark_a_input: None,
            benchmark_a_sync_pending: false,
            benchmark_sql_b_value,
            benchmark_b_input: None,
            benchmark_b_sync_pending: false,
            suppress_input_echo: false,
            _input_subscriptions: Vec::new(),

            active_tab: StorageTab::Partitions,
            loading: false,
            refresh_generation: 0,

            partitions: Vec::new(),
            partitions_grid: None,
            partitions_error: None,

            parts: Vec::new(),
            parts_grid: None,
            parts_error: None,

            merges: Vec::new(),
            merges_grid: None,
            merges_error: None,

            mutations: Vec::new(),
            mutations_grid: None,
            mutations_error: None,

            compression: Vec::new(),
            compression_grid: None,
            compression_error: None,

            action_hint: None,

            benchmark_running: false,
            benchmark_cancel: None,
            benchmark_generation: 0,
            benchmark_result: None,
            benchmark_grid: None,
            benchmark_error: None,

            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(DIALOG_WIDTH), Theme::scaled(DIALOG_HEIGHT)),
            windowed: false,
        };
        this.refresh(cx);
        this
    }

    /// Point an open Storage Studio pane at another connection, database, or table.
    pub fn retarget(
        &mut self,
        context: ToolDialogContext,
        initial_database: Option<String>,
        initial_table: Option<String>,
        cx: &mut gpui::Context<Self>,
    ) {
        if let Some(cancel) = self.benchmark_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.benchmark_running = false;
        self.benchmark_generation += 1;

        self.context = context;
        self.database_value = initial_database
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_default();
        self.database_sync_pending = true;
        self.table_value = initial_table
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_default();
        self.table_sync_pending = true;

        let (sql_a, sql_b) = default_benchmark_queries(
            non_empty_trimmed(&self.database_value).as_deref(),
            non_empty_trimmed(&self.table_value).as_deref(),
        );
        self.benchmark_saved = (sql_a.clone(), sql_b.clone());
        self.benchmark_sql_a_value = sql_a;
        self.benchmark_a_sync_pending = true;
        self.benchmark_sql_b_value = sql_b;
        self.benchmark_b_sync_pending = true;

        self.partitions.clear();
        self.partitions_grid = None;
        self.partitions_error = None;
        self.parts.clear();
        self.parts_grid = None;
        self.parts_error = None;
        self.merges.clear();
        self.merges_grid = None;
        self.merges_error = None;
        self.mutations.clear();
        self.mutations_grid = None;
        self.mutations_error = None;
        self.compression.clear();
        self.compression_grid = None;
        self.compression_error = None;
        self.action_hint = None;
        self.benchmark_result = None;
        self.benchmark_grid = None;
        self.benchmark_error = None;

        self.refresh(cx);
    }

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.database_input.is_none() {
            let initial = self.database_value.clone();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(
                        window,
                        cx,
                        "clickhouse_storage.filter_database_placeholder",
                    ))
                    .default_value(initial)
            });
            let sub = cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => {
                        if this.suppress_input_echo {
                            return;
                        }
                        let next = state.read(cx).value().to_string();
                        if this.database_value != next {
                            this.database_value = next;
                            cx.notify();
                        }
                    }
                    InputEvent::PressEnter { .. } if !this.loading => {
                        this.refresh(cx);
                    }
                    _ => {}
                },
            );
            self.database_input = Some(input);
            self.database_sync_pending = false;
            self._input_subscriptions.push(sub);
        } else if self.database_sync_pending {
            self.database_sync_pending = false;
            if let Some(input) = self.database_input.clone() {
                let value = self.database_value.clone();
                self.suppress_input_echo = true;
                input.update(cx, |state, cx| state.set_value(value, window, cx));
                self.suppress_input_echo = false;
            }
        }

        if self.table_input.is_none() {
            let initial = self.table_value.clone();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(
                        window,
                        cx,
                        "clickhouse_storage.filter_table_placeholder",
                    ))
                    .default_value(initial)
            });
            let sub = cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => {
                        if this.suppress_input_echo {
                            return;
                        }
                        let next = state.read(cx).value().to_string();
                        if this.table_value != next {
                            this.table_value = next;
                            cx.notify();
                        }
                    }
                    InputEvent::PressEnter { .. } if !this.loading => {
                        this.refresh(cx);
                    }
                    _ => {}
                },
            );
            self.table_input = Some(input);
            self.table_sync_pending = false;
            self._input_subscriptions.push(sub);
        } else if self.table_sync_pending {
            self.table_sync_pending = false;
            if let Some(input) = self.table_input.clone() {
                let value = self.table_value.clone();
                self.suppress_input_echo = true;
                input.update(cx, |state, cx| state.set_value(value, window, cx));
                self.suppress_input_echo = false;
            }
        }

        if self.benchmark_a_input.is_none() {
            let initial = self.benchmark_sql_a_value.clone();
            let input = cx.new(|cx| {
                let mut state = TextareaState::new(window, cx)
                    .auto_grow(2, 5)
                    .soft_wrap(false)
                    .placeholder(crate::localization::input_placeholder(
                        window,
                        cx,
                        "clickhouse_storage.benchmark_query_a_placeholder",
                    ));
                if !initial.is_empty() {
                    state.set_value(initial, window, cx);
                }
                state
            });
            let sub = cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        if this.suppress_input_echo {
                            return;
                        }
                        let next = state.read(cx).value().to_string();
                        if this.benchmark_sql_a_value != next {
                            this.benchmark_sql_a_value = next;
                            cx.notify();
                        }
                    }
                },
            );
            self.benchmark_a_input = Some(input);
            self.benchmark_a_sync_pending = false;
            self._input_subscriptions.push(sub);
        } else if self.benchmark_a_sync_pending {
            self.benchmark_a_sync_pending = false;
            if let Some(input) = self.benchmark_a_input.clone() {
                let value = self.benchmark_sql_a_value.clone();
                self.suppress_input_echo = true;
                input.update(cx, |state, cx| state.set_value(value, window, cx));
                self.suppress_input_echo = false;
            }
        }

        if self.benchmark_b_input.is_none() {
            let initial = self.benchmark_sql_b_value.clone();
            let input = cx.new(|cx| {
                let mut state = TextareaState::new(window, cx)
                    .auto_grow(2, 5)
                    .soft_wrap(false)
                    .placeholder(crate::localization::input_placeholder(
                        window,
                        cx,
                        "clickhouse_storage.benchmark_query_b_placeholder",
                    ));
                if !initial.is_empty() {
                    state.set_value(initial, window, cx);
                }
                state
            });
            let sub = cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        if this.suppress_input_echo {
                            return;
                        }
                        let next = state.read(cx).value().to_string();
                        if this.benchmark_sql_b_value != next {
                            this.benchmark_sql_b_value = next;
                            cx.notify();
                        }
                    }
                },
            );
            self.benchmark_b_input = Some(input);
            self.benchmark_b_sync_pending = false;
            self._input_subscriptions.push(sub);
        } else if self.benchmark_b_sync_pending {
            self.benchmark_b_sync_pending = false;
            if let Some(input) = self.benchmark_b_input.clone() {
                let value = self.benchmark_sql_b_value.clone();
                self.suppress_input_echo = true;
                input.update(cx, |state, cx| state.set_value(value, window, cx));
                self.suppress_input_echo = false;
            }
        }
    }

    fn refresh(&mut self, cx: &mut gpui::Context<Self>) {
        self.loading = true;
        self.action_hint = None;
        self.refresh_generation += 1;
        let generation = self.refresh_generation;

        let services = self.context.services.clone();
        let profile = self.context.profile.clone();
        let database = non_empty_trimmed(&self.database_value);
        let table = non_empty_trimmed(&self.table_value);

        let task = cx.background_spawn(run_storage_fetch_on_background(
            services, profile, database, table,
        ));
        cx.spawn(async move |this, cx| {
            if let Some(bundle) = task.await {
                this.update(cx, |this, cx| {
                    this.apply_storage_bundle(generation, bundle, cx);
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
    }

    fn apply_storage_bundle(
        &mut self,
        generation: u64,
        bundle: StorageFetchBundle,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.refresh_generation != generation {
            return;
        }
        self.loading = false;

        match bundle.partitions {
            Ok(rows) => {
                let set = build_partitions_query_set(&rows);
                self.partitions_grid = crate::tool_dialog::build_result_grid(&set, cx);
                self.partitions = rows;
                self.partitions_error = None;
            }
            Err(err) => {
                self.partitions.clear();
                self.partitions_grid = None;
                self.partitions_error = Some(err);
            }
        }

        match bundle.parts {
            Ok(rows) => {
                let set = build_active_parts_query_set(&rows);
                self.parts_grid = crate::tool_dialog::build_result_grid(&set, cx);
                self.parts = rows;
                self.parts_error = None;
            }
            Err(err) => {
                self.parts.clear();
                self.parts_grid = None;
                self.parts_error = Some(err);
            }
        }

        match bundle.merges {
            Ok(rows) => {
                let set = build_active_merges_query_set(&rows);
                self.merges_grid = crate::tool_dialog::build_result_grid(&set, cx);
                self.merges = rows;
                self.merges_error = None;
            }
            Err(err) => {
                self.merges.clear();
                self.merges_grid = None;
                self.merges_error = Some(err);
            }
        }

        match bundle.mutations {
            Ok(rows) => {
                let set = build_mutations_query_set(&rows);
                self.mutations_grid = crate::tool_dialog::build_result_grid(&set, cx);
                self.mutations = rows;
                self.mutations_error = None;
            }
            Err(err) => {
                self.mutations.clear();
                self.mutations_grid = None;
                self.mutations_error = Some(err);
            }
        }

        match bundle.compression {
            Ok(rows) => {
                let set = build_compression_query_set(&rows);
                self.compression_grid = crate::tool_dialog::build_result_grid(&set, cx);
                self.compression = rows;
                self.compression_error = None;
            }
            Err(err) => {
                self.compression.clear();
                self.compression_grid = None;
                self.compression_error = Some(err);
            }
        }

        cx.notify();
    }

    fn emit_script_to_editor(&mut self, sql: String, cx: &mut gpui::Context<Self>) {
        self.action_hint = None;
        cx.emit(ToolDialogEvent::ScriptToEditorForProfile {
            sql,
            profile: Box::new(self.context.profile.clone()),
        });
        if !self.windowed {
            cx.emit(ToolDialogEvent::Close);
        }
        cx.notify();
    }

    fn script_partition_action(&mut self, action: PartitionAction, cx: &mut gpui::Context<Self>) {
        let selected = self
            .partitions_grid
            .as_ref()
            .and_then(|grid| crate::tool_dialog::selected_source_row(grid, cx))
            .and_then(|idx| self.partitions.get(idx));
        let Some(row) = selected else {
            self.action_hint = Some(select_row_hint_text());
            cx.notify();
            return;
        };
        let sql = match action {
            PartitionAction::Optimize => {
                script_optimize_partition(&row.database, &row.table, &row.partition_id, false)
            }
            PartitionAction::Detach => {
                script_detach_partition(&row.database, &row.table, &row.partition_id)
            }
            PartitionAction::Drop => {
                script_drop_partition(&row.database, &row.table, &row.partition_id)
            }
        };
        self.emit_script_to_editor(sql, cx);
    }

    fn script_selected_mutation_kill(&mut self, cx: &mut gpui::Context<Self>) {
        let selected = self
            .mutations_grid
            .as_ref()
            .and_then(|grid| crate::tool_dialog::selected_source_row(grid, cx))
            .and_then(|idx| self.mutations.get(idx));
        let Some(row) = selected else {
            self.action_hint = Some(select_row_hint_text());
            cx.notify();
            return;
        };
        let sql = script_kill_mutation(&row.database, &row.table, &row.mutation_id);
        self.emit_script_to_editor(sql, cx);
    }

    fn script_selected_column_codec(&mut self, cx: &mut gpui::Context<Self>) {
        let selected = self
            .compression_grid
            .as_ref()
            .and_then(|grid| crate::tool_dialog::selected_source_row(grid, cx))
            .and_then(|idx| self.compression.get(idx));
        let Some(row) = selected else {
            self.action_hint = Some(select_row_hint_text());
            cx.notify();
            return;
        };
        let suggestion = row.suggestion.clone().or_else(|| {
            advise_column_codec(
                &row.column_type,
                &row.compression_codec,
                row.compressed_bytes,
                row.uncompressed_bytes,
            )
        });
        let target_type = suggestion
            .as_ref()
            .and_then(|s| s.recommended_type.as_deref())
            .unwrap_or(&row.column_type);
        let target_codec = suggestion
            .as_ref()
            .map(|s| s.recommended_codec.as_str())
            .unwrap_or("CODEC(ZSTD(3))");
        let sql = script_modify_column_codec(
            &row.database,
            &row.table,
            &row.column,
            target_type,
            target_codec,
        );
        self.emit_script_to_editor(sql, cx);
    }

    fn start_benchmark(&mut self, cx: &mut gpui::Context<Self>) {
        if self.benchmark_running {
            return;
        }
        if let Some(prev) = self.benchmark_cancel.take() {
            prev.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.benchmark_cancel = Some(cancel.clone());
        self.benchmark_running = true;
        self.benchmark_error = None;
        self.benchmark_generation += 1;
        let generation = self.benchmark_generation;

        let services = self.context.services.clone();
        let profile = self.context.profile.clone();
        let sql_a = self.benchmark_sql_a_value.clone();
        let sql_b = self.benchmark_sql_b_value.clone();
        let ran = (sql_a.clone(), sql_b.clone());
        let config = BenchmarkConfig {
            warmup_runs: 1,
            measured_runs: 3,
        };

        let task = cx.background_spawn(run_benchmark_on_background(
            services, profile, sql_a, sql_b, config, cancel,
        ));
        cx.spawn(async move |this, cx| {
            if let Some(outcome) = task.await {
                this.update(cx, |this, cx| {
                    if outcome.is_ok() && this.benchmark_generation == generation {
                        this.benchmark_saved = ran;
                    }
                    this.apply_benchmark_outcome(generation, outcome, cx);
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
    }

    fn cancel_benchmark(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(cancel) = self.benchmark_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.benchmark_running = false;
        self.benchmark_generation += 1;
        cx.notify();
    }

    fn apply_benchmark_outcome(
        &mut self,
        generation: u64,
        outcome: Result<BenchmarkComparison, String>,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.benchmark_generation != generation {
            return;
        }
        self.benchmark_running = false;
        self.benchmark_cancel = None;
        match outcome {
            Ok(cmp) => {
                let set = build_benchmark_query_set(&cmp);
                self.benchmark_grid = crate::tool_dialog::build_result_grid(&set, cx);
                self.benchmark_result = Some(cmp);
                self.benchmark_error = None;
            }
            Err(err) => {
                self.benchmark_error = Some(err);
            }
        }
        cx.notify();
    }

    fn open_health_doctor(&mut self, cx: &mut gpui::Context<Self>) {
        cx.emit(ToolDialogEvent::OpenTool(
            AdminToolLink::ClickHouseHealthDoctor,
        ));
    }

    fn close(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if let Some(cancel) = self.benchmark_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if self.windowed {
            window.remove_window();
        } else {
            cx.emit(ToolDialogEvent::Close);
        }
    }

    fn pop_out(&mut self, cx: &mut gpui::Context<Self>) {
        let entity = cx.entity();
        let connection = self.context.profile.name.clone();
        let title = move || pane_title(&connection);
        cx.defer(move |cx| {
            let build_entity = entity.clone();
            let opened = crate::dialog::open_detached(
                crate::dialog::DetachedOptions::localized_with(
                    title,
                    Theme::scaled(DIALOG_WIDTH),
                    Theme::scaled(DIALOG_HEIGHT),
                ),
                None,
                cx,
                move |_, cx| {
                    build_entity.update(cx, |pane, _| pane.windowed = true);
                    build_entity
                },
            );
            if opened.is_some() {
                entity.update(cx, |_, cx| cx.emit(ToolDialogEvent::Close));
            }
        });
    }

    fn tab_label(&self, tab: StorageTab) -> String {
        match tab {
            StorageTab::Partitions => crate::localization::format(
                "clickhouse_storage.tab_partitions",
                &[("count", &self.partitions.len().to_string())],
            ),
            StorageTab::ActiveParts => crate::localization::format(
                "clickhouse_storage.tab_parts",
                &[("count", &self.parts.len().to_string())],
            ),
            StorageTab::ActiveMerges => crate::localization::format(
                "clickhouse_storage.tab_merges",
                &[("count", &self.merges.len().to_string())],
            ),
            StorageTab::Mutations => crate::localization::format(
                "clickhouse_storage.tab_mutations",
                &[("count", &self.mutations.len().to_string())],
            ),
            StorageTab::ColumnCompression => crate::localization::format(
                "clickhouse_storage.tab_compression",
                &[("count", &self.compression.len().to_string())],
            ),
            StorageTab::BenchmarkLab => {
                crate::localization::text("clickhouse_storage.tab_benchmark")
            }
        }
    }

    fn render_grid_box(
        &self,
        grid: &Option<Entity<SqllyDataTable>>,
        error: &Option<String>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let inner = if let Some(err) = error {
            div()
                .p(px(s(12.0)))
                .text_size(px(Theme::font_size_ratio(0.88)))
                .text_color(Theme::error())
                .whitespace_normal()
                .child(err.clone())
                .into_any_element()
        } else if let Some(grid) = grid {
            div().size_full().child(grid.clone()).into_any_element()
        } else {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(Theme::font_size_ratio(0.9)))
                .text_color(Theme::text_dim())
                .child(loading_label_text())
                .into_any_element()
        };

        div()
            .flex_1()
            .min_h(px(0.0))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(s(6.0)))
            .child(inner)
            .into_any_element()
    }

    fn render_partitions_tab(&self, cx: &mut gpui::Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let has_rows = !self.partitions.is_empty();
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(self.render_grid_box(&self.partitions_grid, &self.partitions_error))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(
                        Button::new("ch-storage-script-optimize")
                            .small()
                            .label(crate::localization::text(
                                "clickhouse_storage.script_optimize_partition",
                            ))
                            .disabled(!has_rows)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.script_partition_action(PartitionAction::Optimize, cx)
                            })),
                    )
                    .child(
                        Button::new("ch-storage-script-detach")
                            .small()
                            .label(crate::localization::text(
                                "clickhouse_storage.script_detach_partition",
                            ))
                            .disabled(!has_rows)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.script_partition_action(PartitionAction::Detach, cx)
                            })),
                    )
                    .child(
                        Button::new("ch-storage-script-drop")
                            .small()
                            .danger()
                            .label(crate::localization::text(
                                "clickhouse_storage.script_drop_partition",
                            ))
                            .disabled(!has_rows)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.script_partition_action(PartitionAction::Drop, cx)
                            })),
                    )
                    .children(self.action_hint.clone().map(|hint| {
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::warning())
                            .child(hint)
                    })),
            )
            .into_any_element()
    }

    fn render_mutations_tab(&self, cx: &mut gpui::Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let has_rows = !self.mutations.is_empty();
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(
                div()
                    .px(px(s(10.0)))
                    .py(px(s(6.0)))
                    .bg(Theme::panel_bg())
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .text_size(px(Theme::font_size_ratio(0.84)))
                    .text_color(Theme::text())
                    .whitespace_normal()
                    .child(crate::localization::text(
                        "clickhouse_storage.mutations_async_banner",
                    )),
            )
            .child(self.render_grid_box(&self.mutations_grid, &self.mutations_error))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("ch-storage-script-kill-mutation")
                            .small()
                            .danger()
                            .label(crate::localization::text(
                                "clickhouse_storage.script_kill_mutation",
                            ))
                            .disabled(!has_rows)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.script_selected_mutation_kill(cx)
                            })),
                    )
                    .children(self.action_hint.clone().map(|hint| {
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::warning())
                            .child(hint)
                    })),
            )
            .into_any_element()
    }

    fn render_compression_tab(&self, cx: &mut gpui::Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let has_rows = !self.compression.is_empty();
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(self.render_grid_box(&self.compression_grid, &self.compression_error))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("ch-storage-script-codec")
                            .small()
                            .primary()
                            .label(crate::localization::text(
                                "clickhouse_storage.script_apply_codec",
                            ))
                            .disabled(!has_rows)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.script_selected_column_codec(cx)
                            })),
                    )
                    .children(self.action_hint.clone().map(|hint| {
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::warning())
                            .child(hint)
                    })),
            )
            .into_any_element()
    }

    fn render_benchmark_tab(&self, cx: &mut gpui::Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let run_label = if self.benchmark_running {
            crate::localization::text("clickhouse_storage.benchmark_running_button")
        } else {
            crate::localization::text("clickhouse_storage.benchmark_run_button")
        };

        let mut editors_row = div().flex().flex_row().gap(px(s(8.0)));
        if let Some(input_a) = &self.benchmark_a_input {
            editors_row = editors_row.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(s(3.0)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(Theme::text_dim())
                            .child("A:"),
                    )
                    .child(
                        Textarea::new(input_a)
                            .font_family(Theme::editor_font_family())
                            .disabled(self.benchmark_running),
                    ),
            );
        }
        if let Some(input_b) = &self.benchmark_b_input {
            editors_row = editors_row.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(s(3.0)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(Theme::text_dim())
                            .child("B:"),
                    )
                    .child(
                        Textarea::new(input_b)
                            .font_family(Theme::editor_font_family())
                            .disabled(self.benchmark_running),
                    ),
            );
        }

        let equivalence_badge = self.benchmark_result.as_ref().map(|cmp| {
            let (badge_text, matched) = format_benchmark_equivalence(cmp);
            div()
                .px(px(s(8.0)))
                .py(px(s(3.0)))
                .bg(Theme::panel_bg())
                .border_1()
                .border_color(if matched {
                    Theme::success()
                } else {
                    Theme::warning()
                })
                .rounded(px(s(5.0)))
                .text_size(px(Theme::font_size_ratio(0.82)))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if matched {
                    Theme::success()
                } else {
                    Theme::warning()
                })
                .child(badge_text)
        });

        let controls = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .child(
                Button::new("ch-benchmark-run")
                    .small()
                    .primary()
                    .label(run_label)
                    .disabled(self.benchmark_running)
                    .on_click(cx.listener(|this, _, _window, cx| this.start_benchmark(cx))),
            )
            .child(
                Button::new("ch-benchmark-cancel")
                    .small()
                    .label(crate::localization::text(
                        "clickhouse_storage.benchmark_cancel_button",
                    ))
                    .disabled(!self.benchmark_running)
                    .on_click(cx.listener(|this, _, _window, cx| this.cancel_benchmark(cx))),
            )
            .children(equivalence_badge)
            .child(div().flex_1())
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.78)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "clickhouse_storage.benchmark_readonly_note",
                    )),
            );

        let result_area = if let Some(err) = &self.benchmark_error {
            div()
                .flex_1()
                .min_h(px(0.0))
                .p(px(s(12.0)))
                .border_1()
                .border_color(Theme::border())
                .rounded(px(s(6.0)))
                .text_size(px(Theme::font_size_ratio(0.88)))
                .text_color(Theme::error())
                .whitespace_normal()
                .child(err.clone())
                .into_any_element()
        } else if let Some(grid) = &self.benchmark_grid {
            div()
                .flex_1()
                .min_h(px(0.0))
                .border_1()
                .border_color(Theme::border())
                .rounded(px(s(6.0)))
                .child(grid.clone())
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h(px(0.0))
                .border_1()
                .border_color(Theme::border())
                .rounded(px(s(6.0)))
                .into_any_element()
        };

        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(editors_row)
            .child(controls)
            .child(result_area)
            .into_any_element()
    }
}

impl gpui::Focusable for ClickHouseStorageStudioPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ClickHouseStorageStudioPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        self.ensure_inputs(window, cx);

        let s = Theme::scaled;
        let focus_handle = self.focus_handle.clone();

        let refresh_label = if self.loading {
            loading_label_text()
        } else {
            crate::localization::text("clickhouse_storage.refresh_button")
        };

        let mut filter_bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)));
        if let Some(db_input) = &self.database_input {
            filter_bar =
                filter_bar.child(div().w(px(s(200.0))).child(Input::new(db_input).small()));
        }
        if let Some(tbl_input) = &self.table_input {
            filter_bar =
                filter_bar.child(div().w(px(s(200.0))).child(Input::new(tbl_input).small()));
        }
        filter_bar = filter_bar
            .child(
                Button::new("ch-storage-refresh")
                    .small()
                    .label(refresh_label)
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, _window, cx| this.refresh(cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("ch-storage-open-health")
                    .small()
                    .label(crate::capabilities::AdminTool::ClickHouseHealthDoctor.label())
                    .on_click(cx.listener(|this, _, _window, cx| this.open_health_doctor(cx))),
            );

        let active_tab = self.active_tab;
        let tab_bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .children(StorageTab::ALL.into_iter().map(|tab| {
                let selected = tab == active_tab;
                let label = self.tab_label(tab);
                Button::new(tab.button_id())
                    .small()
                    .when(selected, |b| b.primary())
                    .label(label)
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.active_tab = tab;
                        this.action_hint = None;
                        cx.notify();
                    }))
            }));

        let tab_body = match self.active_tab {
            StorageTab::Partitions => self.render_partitions_tab(cx),
            StorageTab::ActiveParts => self.render_grid_box(&self.parts_grid, &self.parts_error),
            StorageTab::ActiveMerges => self.render_grid_box(&self.merges_grid, &self.merges_error),
            StorageTab::Mutations => self.render_mutations_tab(cx),
            StorageTab::ColumnCompression => self.render_compression_tab(cx),
            StorageTab::BenchmarkLab => self.render_benchmark_tab(cx),
        };

        let body = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .px(px(s(14.0)))
            .py(px(s(10.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.84)))
                    .text_color(Theme::text_dim())
                    .whitespace_normal()
                    .child(crate::localization::text("clickhouse_storage.subtitle")),
            )
            .child(filter_bar)
            .child(tab_bar)
            .child(tab_body);

        let dirty = self.benchmark_sql_a_value != self.benchmark_saved.0
            || self.benchmark_sql_b_value != self.benchmark_saved.1;
        self.frame.set_dirty(dirty);
        let mut dialog = Dialog::new("clickhouse-storage-studio", |this: &mut Self| {
            &mut this.frame
        })
        .title(pane_title(&self.context.profile.name))
        .easy_close(true)
        .key_context("ClickHouseStorageStudioPane")
        .track_focus(&focus_handle)
        .windowed(self.windowed)
        .on_close(|this, window, cx| this.close(window, cx))
        .bare_body()
        .child(body);
        if !self.windowed {
            dialog = dialog.detachable(|this, _window, cx| this.pop_out(cx));
        }
        dialog.build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::admin::clickhouse_benchmark::BenchmarkSeriesSummary;

    #[test]
    fn partitions_parts_merges_and_mutations_convert_cleanly_to_grid_sets() {
        let partitions = vec![PartitionOverviewRow {
            database: "analytics".to_string(),
            table: "events".to_string(),
            partition: "202612".to_string(),
            partition_id: "202612".to_string(),
            active_parts: 14,
            rows: 250_000,
            bytes_on_disk: 10_485_760,
            data_uncompressed_bytes: 52_428_800,
            compression_ratio: 5.0,
            marks: 32,
            min_time: Some("2026-12-01 00:00:00".to_string()),
            max_time: Some("2026-12-14 12:00:00".to_string()),
        }];
        let p_set = build_partitions_query_set(&partitions);
        assert_eq!(p_set.columns.len(), 12);
        assert_eq!(p_set.rows.len(), 1);
        assert_eq!(p_set.rows[0][4], CellValue::I64(14));
        assert_eq!(p_set.rows[0][8], CellValue::F64(5.0));

        let parts = vec![ActivePartRow {
            database: "analytics".to_string(),
            table: "events".to_string(),
            name: "202612_1_14_2".to_string(),
            part_type: "Wide".to_string(),
            partition_id: "202612".to_string(),
            rows: 250_000,
            bytes_on_disk: 10_485_760,
            data_uncompressed_bytes: 52_428_800,
            marks: 32,
            modification_time: "2026-12-14 12:00:00".to_string(),
            disk_name: "default".to_string(),
        }];
        let parts_set = build_active_parts_query_set(&parts);
        assert_eq!(parts_set.columns.len(), 11);
        assert_eq!(parts_set.rows.len(), 1);
        assert_eq!(
            parts_set.rows[0][2],
            CellValue::String("202612_1_14_2".to_string())
        );

        let merges = vec![ActiveMergeRow {
            database: "analytics".to_string(),
            table: "events".to_string(),
            result_part_name: "202612_1_20_3".to_string(),
            elapsed: 12.5,
            progress: 0.425,
            num_parts: 6,
            total_size_bytes_compressed: 20_971_520,
            rows_read: 100_000,
            rows_written: 95_000,
            memory_usage: 4_194_304,
            merge_type: "Regular".to_string(),
            merge_algorithm: "Horizontal".to_string(),
        }];
        let merges_set = build_active_merges_query_set(&merges);
        assert_eq!(merges_set.columns.len(), 12);
        assert_eq!(merges_set.rows.len(), 1);
        assert_eq!(merges_set.rows[0][4], CellValue::F64(42.5));

        let mutations = vec![MutationMonitorRow {
            database: "analytics".to_string(),
            table: "events".to_string(),
            mutation_id: "mutation_42.txt".to_string(),
            command: "DELETE WHERE user_id = 0".to_string(),
            create_time: "2026-12-14 11:00:00".to_string(),
            parts_to_do: 3,
            is_done: false,
            latest_failed_part: String::new(),
            latest_fail_time: None,
            latest_fail_reason: String::new(),
        }];
        let mut_set = build_mutations_query_set(&mutations);
        assert_eq!(mut_set.columns.len(), 10);
        assert_eq!(mut_set.rows.len(), 1);
        assert_eq!(mut_set.rows[0][3], CellValue::Bool(false));
        assert_eq!(mut_set.rows[0][7], CellValue::Null);
    }

    #[test]
    fn compression_grid_populates_codec_advisor_recommendations() {
        let cols = vec![ColumnCompressionRow {
            database: "analytics".to_string(),
            table: "events".to_string(),
            column: "event_type".to_string(),
            column_type: "String".to_string(),
            compression_codec: "LZ4".to_string(),
            compressed_bytes: 8_000_000,
            uncompressed_bytes: 10_000_000,
            compression_ratio: 1.25,
            share_of_table_bytes_pct: 64.5,
            suggestion: None,
        }];
        let set = build_compression_query_set(&cols);
        assert_eq!(set.columns.len(), 12);
        assert_eq!(set.rows.len(), 1);
        assert_eq!(set.columns[5].name, "recommended_codec");
        assert_eq!(
            set.rows[0][5],
            CellValue::String("CODEC(ZSTD(3))".to_string())
        );
        assert_eq!(
            set.rows[0][6],
            CellValue::String("LowCardinality(String)".to_string())
        );
        assert!(matches!(&set.rows[0][10], CellValue::String(r) if r.contains("LowCardinality")));
    }

    #[test]
    fn compression_grid_shows_unknown_ratio_for_compact_parts() {
        let cols = vec![ColumnCompressionRow {
            database: "demo".to_string(),
            table: "page_views".to_string(),
            column: "user_id".to_string(),
            column_type: "UInt64".to_string(),
            compression_codec: "DEFAULT".to_string(),
            compressed_bytes: 0,
            uncompressed_bytes: 0,
            compression_ratio: 0.0,
            share_of_table_bytes_pct: 0.0,
            suggestion: None,
        }];
        let set = build_compression_query_set(&cols);
        assert_eq!(set.columns[4].name, "compression_ratio");
        assert_eq!(set.rows[0][4], CellValue::Null);
        assert_eq!(set.rows[0][5], CellValue::Null);
    }

    #[test]
    fn benchmark_comparison_grid_and_equivalence_badge_format_metrics() {
        let cmp = BenchmarkComparison {
            config: BenchmarkConfig {
                warmup_runs: 1,
                measured_runs: 3,
            },
            a: BenchmarkSeriesSummary {
                label: "A".to_string(),
                sql: "SELECT count() FROM events".to_string(),
                runs: 3,
                samples: Vec::new(),
                wall_min_ms: 38.0,
                wall_p50_ms: 40.0,
                wall_p95_ms: 44.0,
                wall_max_ms: 45.0,
                wall_mean_ms: 40.6,
                server_min_ms: Some(35.0),
                server_p50_ms: Some(36.0),
                server_p95_ms: Some(39.0),
                server_max_ms: Some(40.0),
                mean_rows_scanned: Some(1_000_000.0),
                mean_bytes_scanned: Some(8_000_000.0),
                peak_memory_bytes: Some(2_097_152),
                row_count: 1,
                result_checksum: 99,
                consistent_across_runs: true,
            },
            b: BenchmarkSeriesSummary {
                label: "B".to_string(),
                sql: "SELECT count() FROM events SETTINGS optimize_read_in_order = 1".to_string(),
                runs: 3,
                samples: Vec::new(),
                wall_min_ms: 9.0,
                wall_p50_ms: 10.0,
                wall_p95_ms: 12.0,
                wall_max_ms: 12.5,
                wall_mean_ms: 10.5,
                server_min_ms: Some(8.5),
                server_p50_ms: Some(9.0),
                server_p95_ms: Some(10.0),
                server_max_ms: Some(10.5),
                mean_rows_scanned: Some(100_000.0),
                mean_bytes_scanned: Some(800_000.0),
                peak_memory_bytes: Some(524_288),
                row_count: 1,
                result_checksum: 99,
                consistent_across_runs: true,
            },
            equivalent_results: true,
            wall_speedup_factor: 4.0,
            server_speedup_factor: Some(4.0),
        };

        let (badge, ok) = format_benchmark_equivalence(&cmp);
        assert!(ok);
        assert!(badge.contains("rows: 1"), "{badge}");

        let set = build_benchmark_query_set(&cmp);
        assert_eq!(set.columns.len(), 12);
        assert_eq!(set.rows.len(), 2);
        assert_eq!(set.rows[0][0], CellValue::String("A".to_string()));
        assert_eq!(set.rows[0][11], CellValue::String("1.00x".to_string()));
        assert_eq!(set.rows[1][0], CellValue::String("B".to_string()));
        assert_eq!(set.rows[1][11], CellValue::String("4.00x".to_string()));

        let mut mismatch = cmp;
        mismatch.equivalent_results = false;
        mismatch.b.row_count = 2;
        let (mismatch_badge, mismatch_ok) = format_benchmark_equivalence(&mismatch);
        assert!(!mismatch_ok);
        assert!(
            mismatch_badge.contains("A: 1 rows vs B: 2 rows"),
            "{mismatch_badge}"
        );
    }
}
