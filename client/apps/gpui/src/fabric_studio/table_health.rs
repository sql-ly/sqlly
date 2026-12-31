//! Table health (a lakehouse's tables as their Delta logs describe them)
//! and the live Delta side of Schema drift. Both start from one click on
//! Read Delta logs, which lists the lakehouse's tables in OneLake and reads
//! each table's `_delta_log`, a few at a time. Data files are never read.

use std::collections::BTreeMap;

use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_fabric::delta_log::{CheckpointRefusal, LogGap, LogLimits};
use sqlly_fabric::direct_lake::{DirectLakeReport, audit_direct_lake, model_reads};
use sqlly_fabric::drift::{SqlSchema, compare_live};
use sqlly_fabric::table_health::{
    DOCS_SQL_ENDPOINT_PERFORMANCE, DOCS_TABLE_MAINTENANCE, DOCS_V_ORDER, Flag, HealthFinding,
    LakehouseHealth, LastOp, TABLE_BUDGET, TABLE_CONCURRENCY, TableHealth, megabytes,
    read_lakehouse,
};

use super::*;

/// Every lakehouse's Delta log read, plus endpoint columns handed in for
/// drift. Plain data: no translated text.
#[derive(Clone, Debug, Default)]
pub struct HealthState {
    pub reads: BTreeMap<ResourceKey, Load<LakehouseHealth>>,
    /// Tables read so far in the running read, as "n of m".
    pub progress: Option<(usize, usize)>,
    /// The SQL analytics endpoint's columns per (lakehouse, `schema.table`
    /// or table), once something has read them; `None` when the endpoint
    /// does not show the table.
    pub endpoint: BTreeMap<(ResourceKey, String), Option<SqlSchema>>,
}

impl HealthState {
    pub fn is_loading(&self, key: &ResourceKey) -> bool {
        self.reads.get(key).is_some_and(Load::is_loading)
    }

    /// Reads that never report back (the state was set aside) show as not
    /// read instead of loading forever.
    pub fn settle_loading(&mut self) {
        self.reads.retain(|_, r| !r.is_loading());
        self.progress = None;
    }
}

fn time_travel_sql_for_table(tbl: &TableHealth) -> String {
    let commit = sqlly_fabric::time_travel::DeltaCommit {
        version: tbl.version().unwrap_or(0),
        timestamp: match tbl.last_write {
            sqlly_fabric::table_health::LastOp::Found { at: Some(t), .. } => Some(t),
            _ => Some(Utc::now()),
        },
        operation: None,
        operation_parameters: std::collections::BTreeMap::new(),
        operation_metrics: std::collections::BTreeMap::new(),
        user_name: None,
        engine_info: None,
        files_added: 0,
        bytes_added: 0,
        files_removed: 0,
        bytes_removed: 0,
        schema_changed: false,
        columns: None,
    };
    let default_schema = "dbo";
    let (schema, table) = tbl
        .table
        .name
        .split_once('.')
        .unwrap_or((default_schema, tbl.table.name.as_str()));
    sqlly_fabric::time_travel::time_travel_sql(schema, table, &commit)
}

fn duckdb_query_for_table(
    lakehouse: &ResourceKey,
    tbl: &TableHealth,
) -> Result<sqlly_fabric::duckdb_onelake::DuckDbQuerySpec, String> {
    let target = sqlly_fabric::duckdb_onelake::OneLakeTarget::DeltaTable {
        workspace_id: lakehouse.workspace_id.clone(),
        lakehouse_id: lakehouse.item_id.clone(),
        schema: tbl.table.schema.clone(),
        table: tbl.table.name.clone(),
    };
    sqlly_fabric::duckdb_onelake::generate_duckdb_query(&target, Some(100), true)
}

/// Records a finished read. On live data it also rebuilds this
/// lakehouse's Schema drift tables from the logs' schemas: the Delta side
/// is real, the endpoint side is "not read yet" until its columns arrive.
pub fn apply_health(st: &mut StudioState, health: LakehouseHealth) {
    let key = health.lakehouse.clone();
    if matches!(st.mode, Mode::Live { .. }) {
        let mut targets: Vec<DriftTarget> = st
            .drift
            .ready()
            .map(|t| t.iter().filter(|t| t.lakehouse != key).cloned().collect())
            .unwrap_or_default();
        for table in &health.tables {
            if let Some(schema) = table.delta_schema() {
                let endpoint = st.health.endpoint.get(&(key.clone(), schema.table.clone()));
                targets.push(DriftTarget {
                    lakehouse: key.clone(),
                    report: drift_report(&schema, endpoint),
                });
            }
        }
        // The table on show stays on show wherever the rebuilt list puts
        // it. A selected lakehouse that just got its first tables opens on
        // them.
        st.set_drift_targets(targets);
        let showing_other = st
            .drift
            .ready()
            .and_then(|t| t.get(st.selected_table))
            .is_none_or(|t| t.lakehouse != key);
        if st.selected.as_ref() == Some(&key)
            && showing_other
            && let Some(ix) = st
                .drift
                .ready()
                .and_then(|t| t.iter().position(|t| t.lakehouse == key))
        {
            st.selected_table = ix;
        }
    }
    st.health.reads.insert(key, Load::Ready(health));
}

/// Delta side alone until the endpoint was read; then the full comparison,
/// with a table the endpoint does not show reported as missing there.
fn drift_report(
    schema: &sqlly_fabric::drift::DeltaSchema,
    endpoint: Option<&Option<SqlSchema>>,
) -> sqlly_fabric::drift::DriftReport {
    match endpoint {
        None => compare_live(schema, None),
        Some(sql) => sqlly_fabric::drift::compare(Some(schema), sql.as_ref()),
    }
}

/// Hands the SQL analytics endpoint's columns for one table to Schema
/// drift (`None` when the endpoint does not show the table). `table` is
/// the name drift shows: `schema.table` in a schema-enabled lakehouse,
/// else the table name. Build `sql` with
/// [`sqlly_fabric::drift::sql_schema_from_rows`] from the rows
/// [`sqlly_fabric::drift::sql_columns_query`] returns.
pub fn set_endpoint_columns(
    st: &mut StudioState,
    lakehouse: &ResourceKey,
    table: &str,
    sql: Option<SqlSchema>,
) {
    let k = (lakehouse.clone(), table.to_string());
    st.health.endpoint.insert(k.clone(), sql);
    let endpoint = st.health.endpoint.get(&k);
    let Some(health) = st.health.reads.get(lakehouse).and_then(Load::ready) else {
        return;
    };
    let Some(schema) = health
        .tables
        .iter()
        .filter_map(TableHealth::delta_schema)
        .find(|s| s.table == table)
    else {
        return;
    };
    if let Load::Ready(targets) = &mut st.drift
        && let Some(t) = targets
            .iter_mut()
            .find(|t| &t.lakehouse == lakehouse && t.report.table == table)
    {
        t.report = drift_report(&schema, endpoint);
        st.touch_drift();
    }
}

/// The table grid, rebuilt only when the read or the language changes:
/// kept for (load generation, lakehouse, when it was read, language).
pub type HealthGridCell =
    super::grid_cache::GridCache<(u64, ResourceKey, DateTime<Utc>, u64), Entity<SqllyDataTable>>;

/// The grid's columns and rows. Unknown values say so in words.
pub fn grid_rows(h: &LakehouseHealth) -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let col = |key: &str| ResultColumn {
        name: t(key),
        data_type: "nvarchar".into(),
        nullable: false,
    };
    let columns = [
        "fabric_studio.health.col_table",
        "fabric_studio.health.col_version",
        "fabric_studio.health.col_files",
        "fabric_studio.health.col_size",
        "fabric_studio.health.col_average",
        "fabric_studio.health.col_small",
        "fabric_studio.health.col_partitions",
        "fabric_studio.health.col_last_optimize",
        "fabric_studio.health.col_last_vacuum",
        "fabric_studio.health.col_last_write",
        "fabric_studio.health.col_deletion_vectors",
        "fabric_studio.health.col_v_order",
        "fabric_studio.health.col_protocol",
        "fabric_studio.health.col_findings",
    ]
    .map(col)
    .to_vec();
    let rows = h.tables.iter().map(row_cells).collect();
    (columns, rows)
}

fn not_reported() -> String {
    t("fabric_studio.health.not_reported")
}

fn last_op_text(op: &LastOp) -> String {
    match op {
        LastOp::Found {
            version,
            at: Some(at),
        } => tf(
            "fabric_studio.health.found_at",
            &[("version", version.to_string()), ("time", utc(*at))],
        ),
        LastOp::Found { version, at: None } => tf(
            "fabric_studio.health.found",
            &[("version", version.to_string())],
        ),
        LastOp::NotInRetainedLog => t("fabric_studio.health.not_in_retained_log"),
        LastOp::NotInCommitsRead { read } => tf(
            "fabric_studio.health.not_in_commits_read",
            &[("count", read.to_string())],
        ),
    }
}

fn flag_text(f: Flag) -> String {
    match f {
        Flag::On => t("fabric_studio.health.flag_on"),
        Flag::Off => t("fabric_studio.health.flag_off"),
        Flag::NotReported => not_reported(),
    }
}

fn row_cells(th: &TableHealth) -> Vec<CellValue> {
    let files = th.files();
    let log = th.log.as_ref().ok();
    let version = match (th.version(), log.and_then(|l| l.latest_version)) {
        (Some(v), Some(latest)) if latest > v => tf(
            "fabric_studio.health.version_behind",
            &[("version", v.to_string()), ("latest", latest.to_string())],
        ),
        (Some(v), _) => tf(
            "fabric_studio.health.version_cell",
            &[("version", v.to_string())],
        ),
        (None, _) => not_reported(),
    };
    let small = match (files, th.small_file_share()) {
        (Some(f), Some(share)) => tf(
            "fabric_studio.health.small_value",
            &[
                ("count", f.small_files.to_string()),
                ("percent", format!("{:.0}", share * 100.0)),
            ],
        ),
        (Some(_), None) => "0".into(),
        _ => not_reported(),
    };
    let partitions = match th.partition_columns() {
        Some([]) => t("fabric_studio.health.no_partitions"),
        Some(p) => p.join(", "),
        None => not_reported(),
    };
    let protocol = match th.protocol() {
        Some((r, w)) => {
            let v = |x: Option<i64>| x.map_or_else(not_reported, |n| n.to_string());
            tf(
                "fabric_studio.health.protocol_value",
                &[("reader", v(r)), ("writer", v(w))],
            )
        }
        None => not_reported(),
    };
    let findings = th.findings.len();
    [
        th.table.display(),
        version,
        files.map_or_else(not_reported, |f| f.count.to_string()),
        files.map_or_else(not_reported, |f| megabytes(f.total_bytes)),
        th.average_file_bytes().map_or_else(not_reported, megabytes),
        small,
        partitions,
        last_op_text(&th.last_optimize),
        last_op_text(&th.last_vacuum),
        last_op_text(&th.last_write),
        flag_text(th.deletion_vectors),
        flag_text(th.v_order),
        protocol,
        findings.to_string(),
    ]
    .into_iter()
    .map(CellValue::String)
    .collect()
}

fn gap_text(gap: &LogGap) -> String {
    match gap {
        LogGap::ListingIncomplete { entries } => tf(
            "fabric_studio.health.gap_listing",
            &[("count", entries.to_string())],
        ),
        LogGap::NoLog => t("fabric_studio.health.gap_no_log"),
        LogGap::CheckpointRefused { version, reason } => tf(
            match reason {
                CheckpointRefusal::UuidNamed => "fabric_studio.health.gap_v2_checkpoint",
                CheckpointRefusal::Sidecars => "fabric_studio.health.gap_sidecars",
            },
            &[("version", version.to_string())],
        ),
        LogGap::CheckpointTooLarge {
            version,
            bytes,
            budget,
        } => tf(
            "fabric_studio.health.gap_checkpoint_large",
            &[
                ("version", version.to_string()),
                ("size", megabytes(*bytes)),
                ("budget", megabytes(*budget)),
            ],
        ),
        LogGap::CheckpointUnreadable { version, message } => tf(
            "fabric_studio.health.gap_checkpoint_unreadable",
            &[
                ("version", version.to_string()),
                ("message", message.clone()),
            ],
        ),
        LogGap::NoReplayBase { oldest_retained } => tf(
            "fabric_studio.health.gap_no_base",
            &[("version", oldest_retained.to_string())],
        ),
        LogGap::StateCommitsCapped {
            replayed_to,
            latest,
        } => tf(
            "fabric_studio.health.gap_capped",
            &[
                ("version", replayed_to.to_string()),
                ("latest", latest.to_string()),
            ],
        ),
        LogGap::CommitTooLarge {
            version,
            bytes,
            budget,
        } => tf(
            "fabric_studio.health.gap_commit_large",
            &[
                ("version", version.to_string()),
                ("size", megabytes(*bytes)),
                ("budget", megabytes(*budget)),
            ],
        ),
        LogGap::CommitUnreadable { version, message } => tf(
            "fabric_studio.health.gap_commit_unreadable",
            &[
                ("version", version.to_string()),
                ("message", message.clone()),
            ],
        ),
        LogGap::MissingCommit { version } => tf(
            "fabric_studio.health.gap_missing_commit",
            &[("version", version.to_string())],
        ),
        LogGap::ByteBudget { budget } => tf(
            "fabric_studio.health.gap_byte_budget",
            &[("budget", megabytes(*budget))],
        ),
        LogGap::HistoryCapped { unread } => tf(
            "fabric_studio.health.gap_history",
            &[("count", unread.to_string())],
        ),
    }
}

/// A finding's sentence, naming its table.
fn finding_text(table: &str, f: &HealthFinding) -> String {
    let table = code(table);
    match f {
        HealthFinding::SmallFiles { small, total } => tf(
            "fabric_studio.health.finding_small_files",
            &[
                ("table", table),
                ("small", small.to_string()),
                ("total", total.to_string()),
            ],
        ),
        HealthFinding::NoOptimizeInLog => tf(
            "fabric_studio.health.finding_no_optimize",
            &[("table", table)],
        ),
        HealthFinding::NoVacuumInLog => tf(
            "fabric_studio.health.finding_no_vacuum",
            &[("table", table)],
        ),
        HealthFinding::DeletionVectorFiles { files } => tf(
            "fabric_studio.health.finding_deletion_vectors",
            &[("table", table), ("files", files.to_string())],
        ),
        HealthFinding::PartlyRead(gap) => tf(
            "fabric_studio.health.finding_partly_read",
            &[("table", table), ("reason", gap_text(gap))],
        ),
        HealthFinding::ReadFailed(e) => tf(
            "fabric_studio.health.finding_read_failed",
            &[("table", table), ("error", super::api_error_line(e))],
        ),
    }
}

/// Why Read Delta logs cannot run now, if it cannot.
/// Why Delta logs cannot be read yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadBlocker {
    NeedData,
    NeedLakehouse,
}

fn read_blocker_kind(st: &StudioState) -> Option<ReadBlocker> {
    if matches!(st.mode, Mode::Idle) {
        return Some(ReadBlocker::NeedData);
    }
    match st.selected_item() {
        Some(item) if item.item_type == ItemType::Lakehouse => None,
        _ => Some(ReadBlocker::NeedLakehouse),
    }
}

fn read_blocker(st: &StudioState) -> Option<String> {
    read_blocker_kind(st).map(|kind| match kind {
        ReadBlocker::NeedData => t("fabric_studio.health.need_data"),
        ReadBlocker::NeedLakehouse => t("fabric_studio.health.need_lakehouse"),
    })
}

/// Reports read progress on the view that started the read.
#[derive(Clone)]
struct HealthProgress {
    view: gpui::WeakEntity<FabricStudioView>,
    cx: gpui::AsyncApp,
    generation: u64,
}

impl HealthProgress {
    fn set(&self, done: usize, total: usize) {
        let mut cx = self.cx.clone();
        let generation = self.generation;
        let _ = self.view.update(&mut cx, |view, cx| {
            if view.generation == generation {
                view.state.health.progress = Some((done, total));
                cx.notify();
            }
        });
    }
}

impl FabricStudioView {
    /// Lists the selected lakehouse's tables and reads their Delta logs.
    /// Runs only on this click; nothing polls.
    pub(super) fn read_delta_logs(&mut self, cx: &mut Context<Self>) {
        if read_blocker(&self.state).is_some() {
            return;
        }
        let Some(key) = self.state.selected.clone() else {
            return;
        };
        if self.state.health.is_loading(&key) {
            return;
        }
        self.state.health.reads.insert(key.clone(), Load::Loading);
        self.state.health.progress = None;
        self.notice = None;
        cx.notify();
        if self.state.is_sample() {
            self.read_sample_logs(key, cx);
        } else {
            self.read_live_logs(key, cx);
        }
    }

    fn read_sample_logs(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        let generation = self.generation;
        let now = Utc::now();
        let store = sqlly_fabric::sample::sample_lakehouse_store(now, &key).unwrap_or_default();
        cx.spawn(async move |this, cx| {
            let progress = HealthProgress {
                view: this.clone(),
                cx: cx.clone(),
                generation,
            };
            let result = read_lakehouse(
                &store,
                key.clone(),
                &LogLimits::default(),
                TABLE_CONCURRENCY,
                now,
                FactSource::SampleData,
                |done, total| progress.set(done, total),
            )
            .await
            .map_err(Failure::Api);
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.finish_health(key, result);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn read_live_logs(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        let done_key = key.clone();
        self.with_token_for_scope(
            sqlly_fabric::onelake::STORAGE_SCOPE,
            super::Op::Health,
            cx,
            async move |live, progress| {
                let client = live.onelake(key.clone());
                // Checkpoint decodes and large commit parses leave this
                // thread too, so the other tables' reads keep moving.
                sqlly_fabric::table_health::read_lakehouse_with(
                    &client,
                    key,
                    &LogLimits::default(),
                    TABLE_CONCURRENCY,
                    Utc::now(),
                    FactSource::DeltaLog,
                    |done, total| progress.set(done, total),
                    &transport::BlockingOffload,
                )
                .await
            },
            move |this, result, _cx| {
                let result = match result {
                    Ok(Ok(h)) => Ok(h),
                    Ok(Err(e)) => Err(Failure::Api(e)),
                    Err(f) => Err(f),
                };
                this.finish_health(done_key, result);
            },
        );
    }

    #[cfg(target_arch = "wasm32")]
    fn read_live_logs(&mut self, key: ResourceKey, _cx: &mut Context<Self>) {
        self.finish_health(key, Err(Failure::NotAvailableLive));
    }

    fn finish_health(&mut self, key: ResourceKey, result: Result<LakehouseHealth, Failure>) {
        self.state.health.progress = None;
        match result {
            Ok(h) => {
                apply_health(&mut self.state, h);
            }
            Err(f) => {
                self.state.health.reads.insert(key, Load::Failed(f));
            }
        }
    }

    fn copy_health(&mut self, markdown: bool, cx: &mut Context<Self>) {
        let Some(key) = self.state.selected.clone() else {
            return;
        };
        let Some(h) = self.state.health.reads.get(&key).and_then(Load::ready) else {
            return;
        };
        let name = self.item_name(&key);
        let text = if markdown {
            sqlly_fabric::table_health::to_markdown(h, &name)
        } else {
            sqlly_fabric::table_health::to_csv(h, &name)
        };
        self.copy(text, "fabric_studio.notices.health_copied", cx);
    }

    pub(super) fn build_direct_lake_report(&self) -> Option<DirectLakeReport> {
        let inv = self.state.inventory.ready()?;
        let defs: Vec<(ResourceKey, DecodedDefinition)> = self
            .state
            .definitions
            .iter()
            .filter_map(|(k, l)| l.ready().map(|d| (k.clone(), (**d).clone())))
            .collect();
        Some(audit_models(
            inv,
            &defs,
            self.loaded_capacities(),
            &self.read_tables(),
        ))
    }

    /// Every lakehouse whose logs were read, with its tables.
    pub(super) fn read_tables(&self) -> Vec<(&ResourceKey, &[TableHealth])> {
        self.state
            .health
            .reads
            .values()
            .filter_map(Load::ready)
            .map(|h| (&h.lakehouse, h.tables.as_slice()))
            .collect()
    }

    /// Schema drift on live data before any Delta log was read: one action
    /// that reads the selected lakehouse's logs.
    pub(super) fn render_drift_live_start(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(key) = &self.state.selected
            && self.state.health.is_loading(key)
        {
            return self.render_center_state(
                AppIcon::Loading,
                self.progress_text(),
                t("fabric_studio.health.log_only_note"),
                None,
            );
        }
        let blocker = read_blocker_kind(&self.state);
        let button = primary_button(
            Button::new("fabric-drift-read-logs")
                .label(t("fabric_studio.drift.read_logs_button"))
                .on_click(cx.listener(|this, _, _, cx| this.read_delta_logs(cx))),
            blocker.is_some(),
        );
        let body = match blocker {
            Some(ReadBlocker::NeedData) => t("fabric_studio.drift.live_start_need_data"),
            Some(ReadBlocker::NeedLakehouse) => t("fabric_studio.drift.live_start_need_lakehouse"),
            None => t("fabric_studio.drift.live_start_body"),
        };
        self.render_center_state(
            AppIcon::DiffResults,
            t("fabric_studio.drift.live_start_title"),
            body,
            Some(button),
        )
    }

    fn progress_text(&self) -> String {
        match self.state.health.progress {
            Some((done, total)) if total > 0 => tf(
                "fabric_studio.health.reading_progress",
                &[("done", done.to_string()), ("total", total.to_string())],
            ),
            _ => t("fabric_studio.health.listing_tables"),
        }
    }

    pub(super) fn render_health(&self, cx: &mut Context<Self>) -> AnyElement {
        if matches!(self.state.mode, Mode::Idle) {
            return self.render_not_loaded(cx);
        }
        let item = self.state.selected_item().cloned();
        let key = item.as_ref().map(|i| i.key.clone());
        let read = key.as_ref().and_then(|k| self.state.health.reads.get(k));
        let loading = read.is_some_and(Load::is_loading);
        let ready = read.and_then(Load::ready);
        let blocker = read_blocker(&self.state);

        let read_button = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .child(primary_button(
                Button::new("fabric-health-read")
                    .small()
                    .label(if loading {
                        self.progress_text()
                    } else {
                        t("fabric_studio.health.read_button")
                    })
                    .tooltip(t("fabric_studio.health.read_tooltip"))
                    .on_click(cx.listener(|this, _, _, cx| this.read_delta_logs(cx))),
                blocker.is_some() || loading,
            ))
            .when_some(blocker, |d, reason| d.child(disabled_reason(reason)));
        let copy_buttons = ready.is_some().then(|| {
            div()
                .flex()
                .flex_row()
                .gap(s(6.0))
                .child(
                    Button::new("fabric-health-copy-csv")
                        .small()
                        .outline()
                        .label(t("fabric_studio.health.copy_csv"))
                        .on_click(cx.listener(|this, _, _, cx| this.copy_health(false, cx))),
                )
                .child(
                    Button::new("fabric-health-copy-md")
                        .small()
                        .outline()
                        .label(t("fabric_studio.health.copy_markdown"))
                        .on_click(cx.listener(|this, _, _, cx| this.copy_health(true, cx))),
                )
                .child(
                    Button::new("fabric-health-copy-json")
                        .small()
                        .outline()
                        .label(t("fabric_studio.table_health.copy_json"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(key) = this.state.selected.clone()
                                && let Some(h) =
                                    this.state.health.reads.get(&key).and_then(Load::ready)
                            {
                                let name = this.item_name(&key);
                                let json =
                                    sqlly_fabric::surface_export::table_health_to_json(h, &name);
                                this.copy(json, "fabric_studio.notices.copied", cx);
                            }
                        })),
                )
                .child(
                    Button::new("fabric-health-direct-lake-md")
                        .small()
                        .outline()
                        .label(t("fabric_studio.table_health.copy_direct_lake_md"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(report) = this.build_direct_lake_report() {
                                this.copy(
                                    sqlly_fabric::direct_lake::direct_lake_to_markdown(&report),
                                    "fabric_studio.notices.copied",
                                    cx,
                                );
                            }
                        })),
                )
                .child(
                    Button::new("fabric-health-direct-lake-json")
                        .small()
                        .outline()
                        .label(t("fabric_studio.table_health.copy_direct_lake_json"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(report) = this.build_direct_lake_report()
                                && let Ok(json) =
                                    sqlly_fabric::direct_lake::direct_lake_to_json(&report)
                            {
                                this.copy(json, "fabric_studio.notices.copied", cx);
                            }
                        })),
                )
                .child(
                    Button::new("fabric-health-time-travel-sql")
                        .small()
                        .outline()
                        .label(t("fabric_studio.table_health.copy_time_travel_sql"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(key) = this.state.selected.clone()
                                && let Some(h) =
                                    this.state.health.reads.get(&key).and_then(Load::ready)
                                && let Some(tbl) = h.tables.first()
                            {
                                let sql = time_travel_sql_for_table(tbl);
                                this.copy(sql, "fabric_studio.notices.copied", cx);
                            }
                        })),
                )
        });
        // The Direct Lake report compares model sizes with the capacity's
        // limits, so it says less while no capacity is loaded.
        let no_capacities = copy_buttons.is_some() && self.loaded_capacities().is_empty();
        let header = self
            .section_header(Section::Health, cx)
            .when_some(item.as_ref(), |d, item| d.child(self.item_scope(item)))
            .child(div().flex_1())
            .when_some(copy_buttons, |d, b| d.child(b))
            .child(read_button);

        let note = div()
            .px(s(16.0))
            .py(s(6.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(s(6.0))
            .border_b_1()
            .border_color(Theme::border())
            .text_size(px(Theme::font_size_ratio(0.88)))
            .text_color(Theme::text_dim())
            .child(icon(AppIcon::Info, Theme::text_dim()))
            .child(t("fabric_studio.health.log_only_note"));

        let body: AnyElement = match read {
            None => self.render_center_state(
                AppIcon::Diagnostics,
                t("fabric_studio.health.empty_title"),
                t("fabric_studio.health.empty_body"),
                None,
            ),
            Some(Load::Loading) => self.render_center_state(
                AppIcon::Loading,
                self.progress_text(),
                String::new(),
                None,
            ),
            Some(Load::Failed(Failure::Api(ApiError::NotFound { .. }))) => self
                .render_center_state(
                    AppIcon::Table,
                    t("fabric_studio.health.no_tables_title"),
                    t("fabric_studio.health.no_tables_body"),
                    None,
                ),
            Some(Load::Failed(f)) => self.render_failure(f, RetryTarget::Nothing, cx),
            Some(Load::NotLoaded) => self.render_not_loaded(cx),
            Some(Load::Ready(h)) if h.tables.is_empty() => self.render_center_state(
                AppIcon::Table,
                t("fabric_studio.health.no_tables_title"),
                t("fabric_studio.health.no_tables_body"),
                None,
            ),
            Some(Load::Ready(h)) => self.render_health_ready(h, cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(note)
            .when(no_capacities, |d| {
                d.child(
                    div()
                        .px(s(16.0))
                        .py(s(6.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(s(8.0))
                        .child(icon(AppIcon::Info, Theme::text_dim()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(Theme::text_dim())
                                .child(t("fabric_studio.table_health.direct_lake_no_capacities")),
                        )
                        .child(
                            Button::new("fabric-health-open-models")
                                .small()
                                .outline()
                                .label(t("fabric_studio.table_health.open_models"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.select_section(Section::Models, cx);
                                })),
                        ),
                )
            })
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn health_grid(
        &self,
        h: &LakehouseHealth,
        cx: &mut Context<Self>,
    ) -> Option<Entity<SqllyDataTable>> {
        let sig = (
            self.generation,
            h.lakehouse.clone(),
            h.read_at,
            crate::localization::chrome_revision(),
        );
        self.health_grid.get_or_build(sig, || {
            let (columns, rows) = grid_rows(h);
            crate::tool_dialog::build_result_grid(
                &crate::tool_dialog::ToolQuerySet { columns, rows },
                cx,
            )
        })
    }

    fn render_health_ready(&self, h: &LakehouseHealth, cx: &mut Context<Self>) -> AnyElement {
        let source = source_label(h.source);
        let scope = tf(
            if h.tables.len() == 1 {
                "fabric_studio.health.scope_line_one"
            } else {
                "fabric_studio.health.scope_line"
            },
            &[
                ("count", h.tables.len().to_string()),
                ("source", source),
                ("time", utc(h.read_at)),
            ],
        );
        let mut partial = Vec::new();
        if h.tables_not_read > 0 {
            partial.push(tf(
                "fabric_studio.health.partial_not_read",
                &[
                    ("count", h.tables_not_read.to_string()),
                    ("budget", TABLE_BUDGET.to_string()),
                ],
            ));
        }
        if !h.discovery.failed_schemas.is_empty() {
            let names = h
                .discovery
                .failed_schemas
                .iter()
                .map(|(n, _)| code(n))
                .collect::<Vec<_>>()
                .join(", ");
            partial.push(tf(
                "fabric_studio.health.partial_folders",
                &[("folders", names)],
            ));
        } else if !h.discovery.complete {
            partial.push(t("fabric_studio.health.partial_listing"));
        }

        let grid = self.health_grid(h, cx);
        let rows_shown = h.tables.len().clamp(1, 12) as f32;
        let grid_height = (rows_shown + 1.5) * Theme::row_height() + Theme::scaled(16.0);

        let mut duckdb_rows = div().flex().flex_col().gap(s(4.0));
        let mut readable_tables = 0usize;
        for (ix, th) in h.tables.iter().enumerate() {
            if th.log.is_err() {
                continue;
            }
            let Ok(spec) = duckdb_query_for_table(&h.lakehouse, th) else {
                continue;
            };
            readable_tables += 1;
            let table_display = th.table.display();
            let title = tf(
                "fabric_studio.table_health.duckdb_tab_title",
                &[("table", table_display.as_str())],
            );
            let sql = spec.sql;
            duckdb_rows = duckdb_rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(s(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .font_family(mono())
                            .text_color(Theme::text())
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(table_display),
                    )
                    .child(
                        Button::new(("fabric-health-duckdb", ix))
                            .small()
                            .outline()
                            .label(t("fabric_studio.table_health.duckdb_button"))
                            .tooltip(t("fabric_studio.table_health.duckdb_button_tooltip"))
                            .on_click(cx.listener(move |_this, _, _, cx| {
                                cx.emit(FabricStudioEvent::OpenDuckDbQuery {
                                    title: title.clone(),
                                    sql: sql.clone(),
                                });
                            })),
                    ),
            );
        }

        let warn = || glyph(IconName::TriangleAlert, Theme::warning());
        let mut findings = div().flex().flex_col().gap(s(6.0));
        let mut shown = 0usize;
        for th in &h.tables {
            for f in &th.findings {
                let ix = shown;
                shown += 1;
                let url = f.docs_url();
                let mark = match f {
                    HealthFinding::PartlyRead(_) | HealthFinding::DeletionVectorFiles { .. } => {
                        icon(AppIcon::Info, Theme::text_dim())
                    }
                    _ => warn(),
                };
                findings = findings.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(s(8.0))
                        .child(div().flex_none().pt(s(3.0)).child(mark))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(code_text(finding_text(&th.table.display(), f))),
                        )
                        .child(
                            Button::new(("fabric-health-doc", ix))
                                .small()
                                .ghost()
                                .label(t("fabric_studio.health.docs_link"))
                                .tooltip(url)
                                .on_click(move |_, _, cx| cx.open_url(url)),
                        ),
                );
            }
        }
        if shown == 0 {
            findings = findings.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .child(glyph(IconName::CircleCheck, Theme::success()))
                    .child(t("fabric_studio.health.no_findings")),
            );
        }

        let link = |id: &'static str, label: &'static str, url: &'static str| {
            Button::new(id)
                .small()
                .ghost()
                .label(t(label))
                .tooltip(url)
                .on_click(move |_, _, cx| cx.open_url(url))
        };
        let about = div()
            .flex()
            .flex_col()
            .gap(s(4.0))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t("fabric_studio.health.about_title")),
            )
            .child(
                div()
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.health.small_note")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(s(4.0))
                    .child(link(
                        "fabric-health-doc-maintenance",
                        "fabric_studio.health.docs_maintenance",
                        DOCS_TABLE_MAINTENANCE,
                    ))
                    .child(link(
                        "fabric-health-doc-vorder",
                        "fabric_studio.health.docs_v_order",
                        DOCS_V_ORDER,
                    ))
                    .child(link(
                        "fabric-health-doc-sql",
                        "fabric_studio.health.docs_sql_endpoint",
                        DOCS_SQL_ENDPOINT_PERFORMANCE,
                    )),
            );

        div()
            .id("fabric-health-body")
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(s(16.0))
                    .p(s(16.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(s(2.0))
                            .child(div().text_color(Theme::text_dim()).child(scope))
                            .children(partial.into_iter().map(|p| {
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(s(6.0))
                                    .child(warn())
                                    .child(code_text(p))
                            })),
                    )
                    .when_some(grid, |d, grid| {
                        d.child(div().h(px(grid_height)).child(grid))
                    })
                    .child(self.render_maintenance_panel(h, cx))
                    .when(readable_tables > 0, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(s(6.0))
                                .max_w(s(SECTION_MAX_WIDTH))
                                .child(
                                    div().font_weight(FontWeight::SEMIBOLD).child(t(
                                        "fabric_studio.table_health.duckdb_section_title",
                                    )),
                                )
                                .child(duckdb_rows),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(s(8.0))
                            .max_w(s(SECTION_MAX_WIDTH))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t("fabric_studio.health.findings_title")),
                            )
                            .child(findings),
                    )
                    .child(div().max_w(s(SECTION_MAX_WIDTH)).child(about)),
            )
            .into_any_element()
    }
}

/// Audits each model against the tables of the lakehouses it reads, so that a
/// table with the same name elsewhere does not answer for it.
pub(super) fn audit_models(
    inv: &Inventory,
    defs: &[(ResourceKey, DecodedDefinition)],
    capacities: &[sqlly_fabric::workspace_meta::Capacity],
    reads: &[(&ResourceKey, &[TableHealth])],
) -> DirectLakeReport {
    let mut all = audit_direct_lake(inv, &[], capacities, &[]);
    for one in defs {
        let tables: Vec<TableHealth> = reads
            .iter()
            .filter(|(lake, _)| model_reads(&one.1, inv, lake))
            .flat_map(|(_, tables)| tables.iter().cloned())
            .collect();
        let r = audit_direct_lake(inv, std::slice::from_ref(one), capacities, &tables);
        all.models_inspected += r.models_inspected;
        all.direct_lake_models += r.direct_lake_models;
        all.tables_audited += r.tables_audited;
        all.over_limit += r.over_limit;
        all.high_risk += r.high_risk;
        all.elevated_risk += r.elevated_risk;
        all.not_checked += r.not_checked;
        all.low_risk += r.low_risk;
        all.models.extend(r.models);
        all.audits.extend(r.audits);
    }
    // Worst first over all models, as the core sorts one report.
    all.audits.sort_by(|a, b| {
        b.risk
            .cmp(&a.risk)
            .then_with(|| a.model_name.cmp(&b.model_name))
            .then_with(|| a.table_name.cmp(&b.table_name))
    });
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_is_only_audited_with_the_tables_of_its_own_lakehouse() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let gold = gold(&st);
        let inv = st.inventory.ready().unwrap();
        let model = inv
            .items
            .iter()
            .find(|i| i.item_type == ItemType::SemanticModel)
            .unwrap()
            .key
            .clone();
        let health = read(&gold, FactSource::DeltaLog);
        let table = health
            .tables
            .iter()
            .find(|t| t.files().is_some())
            .expect("a table whose files were read")
            .table
            .name
            .clone();
        let def = |lakehouse: &str| {
            DecodedDefinition {
            format: Some("TMDL".into()),
            parts: [
                (
                    "definition/expressions.tmdl",
                    format!("expression DL = AzureStorage.DataLake(\"https://onelake.dfs.fabric.microsoft.com/w/{lakehouse}\")"),
                ),
                (
                    "definition/tables/T.tmdl",
                    format!("table T\n\tpartition T = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: {table}\n"),
                ),
            ]
            .into_iter()
            .map(|(path, text)| sqlly_fabric::definition::DecodedPart {
                path: path.into(),
                kind: sqlly_fabric::definition::PartKind::Text,
                bytes: text.as_bytes().to_vec(),
                sha256: String::new(),
                text: Some(text),
            })
            .collect(),
            rejected: Vec::new(),
        }
        };
        let audit = |lakehouses: &[&str]| {
            let defs: Vec<_> = lakehouses.iter().map(|l| (model.clone(), def(l))).collect();
            audit_models(inv, &defs, &[], &[(&gold, health.tables.as_slice())])
        };
        let own = audit(&[gold.item_id.as_str()]);
        let other = audit(&["00000000-dead-beef-0000-000000000000"]);
        assert_eq!((own.tables_audited, other.tables_audited), (1, 1));
        assert!(own.audits[0].total_bytes.is_some());
        assert!(other.audits[0].total_bytes.is_none());
        let both = audit(&[
            gold.item_id.as_str(),
            "00000000-dead-beef-0000-000000000000",
        ]);
        assert_eq!((both.models_inspected, both.audits.len()), (2, 2));
        assert_eq!(both.not_checked, own.not_checked + other.not_checked);
    }

    fn now() -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(2026, 12, 10, 8, 0, 0).unwrap()
    }

    fn gold(st: &StudioState) -> ResourceKey {
        st.inventory
            .ready()
            .unwrap()
            .items
            .iter()
            .find(|i| i.item_type == ItemType::Lakehouse && i.display_name == "GoldLakehouse")
            .unwrap()
            .key
            .clone()
    }

    fn read(key: &ResourceKey, source: FactSource) -> LakehouseHealth {
        let store = sqlly_fabric::sample::sample_lakehouse_store(now(), key).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime
            .block_on(read_lakehouse(
                &store,
                key.clone(),
                &LogLimits::default(),
                TABLE_CONCURRENCY,
                now(),
                source,
                |_, _| {},
            ))
            .unwrap()
    }

    #[test]
    fn live_reads_feed_schema_drift_with_the_endpoint_not_read() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let key = gold(&st);
        // Pretend this inventory is live.
        st.mode = Mode::Live {
            account: "a@b.example".into(),
        };
        st.drift = Load::NotLoaded;
        st.select_item(key.clone());
        apply_health(&mut st, read(&key, FactSource::DeltaLog));
        let targets = st.drift.ready().unwrap();
        assert_eq!(targets.len(), 2);
        assert!(targets.iter().all(|t| t.report.endpoint_not_read()));
        let orders = targets.iter().find(|t| t.report.table == "orders").unwrap();
        assert_eq!(orders.report.delta_version, Some(124));
        assert_eq!(targets[st.selected_table].lakehouse, key);

        // Stream A's endpoint columns turn it into a real comparison.
        let sql = sqlly_fabric::drift::sql_schema_from_rows(
            "dbo",
            "orders",
            now(),
            None,
            None,
            [("OrderId".to_string(), "bigint".to_string())],
        );
        set_endpoint_columns(&mut st, &key, "orders", Some(sql));
        let orders = st
            .drift
            .ready()
            .unwrap()
            .iter()
            .find(|t| t.report.table == "orders")
            .unwrap();
        assert!(!orders.report.endpoint_not_read());
        assert!(orders.report.difference_count() > 0);
        // Rereading keeps the endpoint side.
        apply_health(&mut st, read(&key, FactSource::DeltaLog));
        let orders = st
            .drift
            .ready()
            .unwrap()
            .iter()
            .find(|t| t.report.table == "orders")
            .unwrap();
        assert!(!orders.report.endpoint_not_read());
    }

    #[test]
    fn sample_reads_leave_sample_drift_alone() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let key = gold(&st);
        let before = st.drift.clone();
        apply_health(&mut st, read(&key, FactSource::SampleData));
        assert_eq!(st.drift, before);
        assert!(st.health.reads.get(&key).and_then(Load::ready).is_some());
    }

    #[test]
    fn the_read_needs_a_lakehouse() {
        let mut st = StudioState::new();
        assert!(read_blocker(&st).is_some());
        st.load_sample(now());
        let key = gold(&st);
        st.select_item(key);
        assert_eq!(read_blocker(&st), None);
        let other = st
            .inventory
            .ready()
            .unwrap()
            .items
            .iter()
            .find(|i| i.item_type != ItemType::Lakehouse)
            .unwrap()
            .key
            .clone();
        st.select_item(other);
        assert!(read_blocker(&st).is_some());
    }

    #[test]
    fn settling_drops_reads_that_will_never_report() {
        let mut h = HealthState::default();
        let k = ResourceKey {
            workspace_id: "w".into(),
            item_id: "i".into(),
        };
        h.reads.insert(k.clone(), Load::Loading);
        h.progress = Some((1, 3));
        h.settle_loading();
        assert!(h.reads.is_empty() && h.progress.is_none());
    }

    #[test]
    fn reading_one_lakehouse_again_leaves_another_lakehouses_table_on_show() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let key = gold(&st);
        st.mode = Mode::Live {
            account: "a@b.example".into(),
        };
        st.drift = Load::NotLoaded;
        apply_health(&mut st, read(&key, FactSource::DeltaLog));
        // A table of some other lakehouse, listed after this one's.
        let mut other = key.clone();
        other.item_id = "another-lakehouse".into();
        let mut targets = st.drift.ready().unwrap().clone();
        let mut foreign = targets[0].clone();
        foreign.lakehouse = other.clone();
        targets.push(foreign.clone());
        st.set_drift_targets(targets);
        st.selected = Some(other.clone());
        st.selected_table = st.drift.ready().unwrap().len() - 1;
        let rev = st.drift_rev;
        // Reading the first lakehouse again moves its tables to the end.
        apply_health(&mut st, read(&key, FactSource::DeltaLog));
        let targets = st.drift.ready().unwrap();
        assert_eq!(targets[st.selected_table], foreign);
        assert_eq!(st.selected_table, 0);
        assert!(st.drift_rev > rev, "the table chooser is refilled");
    }

    #[test]
    fn duckdb_query_builds_zero_cu_abfss_script() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let key = gold(&st);
        let health = read(&key, FactSource::SampleData);
        let tbl = health.tables.iter().find(|t| t.log.is_ok()).unwrap();
        let spec = duckdb_query_for_table(&key, tbl).unwrap();
        assert!(spec.abfss_uri.starts_with("abfss://"));
        assert!(spec.sql.contains("delta_scan("));
        assert!(spec.sql.contains("0 Fabric CUs"));
    }
}
