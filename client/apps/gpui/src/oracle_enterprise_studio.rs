//! Oracle Enterprise Studio — unified Toad-grade DBA & PL/SQL workspace.
//!
//! Covers 16 enterprise workspaces and 60 live dictionary / V$ / GV$ / DBA_* / AWR
//! telemetry views, paired with row-context-aware, script-first action generators
//! that emit reviewed Oracle SQL, PL/SQL, RMAN, Data Guard, Data Pump
//! (`expdp`/`impdp` + `DBMS_DATAPUMP`), and SQL*Loader (`.ctl`) scripts into an
//! editor tab via [`ToolDialogEvent::ScriptToEditor`]. Two views go beyond one
//! query and one grid: the PL/SQL source outline ([`plsql_source`]) and the
//! trace file analyzer ([`trace`]).

mod plsql_source;
#[cfg(not(target_arch = "wasm32"))]
mod trace;

use gpui::{
    AppContext as _, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::oracle_enterprise::{self, DataPumpSpec, OracleStudioSubView, OracleStudioTab};

use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};

impl EventEmitter<ToolDialogEvent> for OracleEnterpriseStudioPane {}

/// Rows the PL/SQL object list shows; the grid's own filter narrows it.
const MAX_LISTED_OBJECTS: usize = 10_000;

/// The tab's views this build can show: the browser has no local files to
/// open a trace from.
fn visible_subviews(tab: OracleStudioTab) -> impl Iterator<Item = OracleStudioSubView> {
    tab.subviews().iter().copied().filter(|view| {
        *view != OracleStudioSubView::TraceAnalyzer || cfg!(not(target_arch = "wasm32"))
    })
}

pub struct OracleEnterpriseStudioPane {
    context: ToolDialogContext,
    tab: OracleStudioTab,
    subview: OracleStudioSubView,
    grid: Option<Entity<SqllyDataTable>>,
    columns: Vec<ResultColumn>,
    rows: Vec<Vec<CellValue>>,
    row_count: usize,
    error: Option<String>,
    loading: bool,
    refresh_generation: u64,
    refresh_in_flight: bool,
    focus_handle: FocusHandle,
    frame: DialogFrame,
    windowed: bool,
    source_view: Entity<plsql_source::PlsqlSourceView>,
    #[cfg(not(target_arch = "wasm32"))]
    trace_view: Entity<trace::TraceView>,
    _source_events: Subscription,
    _object_watch: Option<Subscription>,
}

impl OracleEnterpriseStudioPane {
    pub fn new(
        context: ToolDialogContext,
        initial_tab: OracleStudioTab,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let initial_subview = initial_tab
            .subviews()
            .first()
            .copied()
            .unwrap_or(OracleStudioSubView::HealthSummary);
        let source_view = cx.new(|_| plsql_source::PlsqlSourceView::new(context.clone()));
        let source_events = cx.subscribe(&source_view, |_, _, event: &ToolDialogEvent, cx| {
            cx.emit(event.clone());
        });
        let mut this = Self {
            context,
            tab: initial_tab,
            subview: initial_subview,
            grid: None,
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            error: None,
            loading: true,
            refresh_generation: 0,
            refresh_in_flight: false,
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(1320.0), Theme::scaled(680.0)),
            windowed: false,
            source_view,
            #[cfg(not(target_arch = "wasm32"))]
            trace_view: cx.new(|_| trace::TraceView::new()),
            _source_events: source_events,
            _object_watch: None,
        };
        this.refresh(cx);
        this
    }

    fn switch_tab(&mut self, tab: OracleStudioTab, cx: &mut gpui::Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            self.subview = tab
                .subviews()
                .first()
                .copied()
                .unwrap_or(OracleStudioSubView::HealthSummary);
            self.reset_and_refresh(cx);
        }
    }

    fn switch_subview(&mut self, subview: OracleStudioSubView, cx: &mut gpui::Context<Self>) {
        if self.subview != subview {
            self.subview = subview;
            self.reset_and_refresh(cx);
        }
    }

    fn reset_and_refresh(&mut self, cx: &mut gpui::Context<Self>) {
        self.grid = None;
        self._object_watch = None;
        self.row_count = 0;
        self.error = None;
        self.loading = true;
        self.refresh_generation += 1;
        self.refresh_in_flight = false;
        self.refresh(cx);
    }

    fn refresh(&mut self, cx: &mut gpui::Context<Self>) {
        if self.refresh_in_flight {
            return;
        }
        let Some(sql) = self.subview.query_sql() else {
            self.loading = false;
            cx.notify();
            return;
        };
        let lists_source = self.subview == OracleStudioSubView::PlsqlOutline;
        let row_cap = if lists_source {
            MAX_LISTED_OBJECTS
        } else {
            crate::tool_dialog::TOOL_QUERY_ROW_CAP
        };
        self.refresh_in_flight = true;
        self.refresh_generation += 1;
        let generation = self.refresh_generation;
        let on_done = move |this: &mut Self,
                            outcome: crate::tool_dialog::ToolQueryOutcome,
                            cx: &mut gpui::Context<Self>| {
            if this.refresh_generation != generation {
                return;
            }
            this.refresh_in_flight = false;
            this.loading = false;
            if let Some(err) = outcome.error {
                this.error = Some(err);
                this.grid = None;
                this.row_count = 0;
            } else {
                this.error = None;
                let set = outcome.sets.into_iter().next().unwrap_or_default();
                this.row_count = set.rows.len();
                this.grid = crate::tool_dialog::build_result_grid(&set, cx);
                this.columns = set.columns;
                this.rows = set.rows;
            }
            if lists_source {
                this.watch_object_list(cx);
            }
            cx.notify();
        };
        crate::tool_dialog::run_query_with_cap(
            &self.context,
            sql.to_string(),
            row_cap,
            cx,
            on_done,
        );
        cx.notify();
    }

    /// The outline follows the object list's selection. A refreshed list
    /// starts without one, so the source on screen is read again too.
    fn watch_object_list(&mut self, cx: &mut gpui::Context<Self>) {
        self.source_view.update(cx, |view, cx| view.reload(cx));
        self._object_watch = self.grid.as_ref().map(|grid| {
            let state = grid.read(cx).state.clone();
            cx.observe(&state, |this, _, cx| this.show_selected_object(cx))
        });
    }

    fn show_selected_object(&mut self, cx: &mut gpui::Context<Self>) {
        let (Some(owner), Some(name), Some(object_type)) = (
            self.selected_cell_str("owner", cx),
            self.selected_cell_str("object_name", cx),
            self.selected_cell_str("object_type", cx),
        ) else {
            return;
        };
        let object = plsql_source::SourceObject {
            owner,
            name,
            object_type,
        };
        self.source_view
            .update(cx, |view, cx| view.show(Some(object), cx));
    }

    /// What the active view shows instead of one full-width grid.
    fn custom_body(&self, grid: gpui::AnyElement) -> gpui::AnyElement {
        let gap = px(Theme::scaled(10.0));
        match self.subview {
            OracleStudioSubView::PlsqlOutline => div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .gap(gap)
                .child(div().w_2_5().h_full().flex().flex_col().child(grid))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .h_full()
                        .child(self.source_view.clone()),
                )
                .into_any_element(),
            #[cfg(not(target_arch = "wasm32"))]
            OracleStudioSubView::TraceAnalyzer => div()
                .flex_1()
                .min_h(px(0.0))
                .child(self.trace_view.clone())
                .into_any_element(),
            _ => grid,
        }
    }

    fn script_to_editor(&self, sql: String, cx: &mut gpui::Context<Self>) {
        cx.emit(ToolDialogEvent::ScriptToEditor { sql });
    }

    fn current_schema(&self) -> String {
        self.context
            .profile
            .authentication
            .username()
            .map(|u| u.trim().to_ascii_uppercase())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| "HR".to_string())
    }

    fn close(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.windowed {
            window.remove_window();
        } else {
            cx.emit(ToolDialogEvent::Close);
        }
    }

    fn pop_out(&mut self, cx: &mut gpui::Context<Self>) {
        let entity = cx.entity();
        let connection = self.context.profile.name.clone();
        let title = move || {
            crate::localization::format(
                "oracle_studio.window_title",
                &[("connection", &connection)],
            )
        };
        cx.defer(move |cx| {
            let build_entity = entity.clone();
            let opened = crate::dialog::open_detached(
                crate::dialog::DetachedOptions::localized_with(
                    title,
                    Theme::scaled(1180.0),
                    Theme::scaled(700.0),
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

    fn selected_cell_str(&self, col_name: &str, cx: &gpui::App) -> Option<String> {
        let grid = self.grid.as_ref()?;
        let row_idx = crate::tool_dialog::selected_source_row(grid, cx)?;
        let row = self.rows.get(row_idx)?;
        let col_idx = self
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(col_name))?;
        let val = row.get(col_idx)?;
        let s = match val {
            CellValue::Null | CellValue::Bytes(_) => return None,
            CellValue::String(t) => t.trim().to_string(),
            CellValue::I64(i) => i.to_string(),
            CellValue::F64(f) => f.to_string(),
            CellValue::Bool(b) => b.to_string(),
        };
        if s.is_empty() { None } else { Some(s) }
    }

    fn selected_i64(&self, col_name: &str, fallback: i64, cx: &gpui::App) -> i64 {
        self.selected_cell_str(col_name, cx)
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(fallback)
    }

    /// Context-sensitive, row-aware enterprise DBA script actions for the active workspace tab.
    fn action_buttons(&self, cx: &mut gpui::Context<Self>) -> Vec<gpui::AnyElement> {
        let default_schema = self.current_schema();
        let owner = self
            .selected_cell_str("owner", cx)
            .or_else(|| self.selected_cell_str("table_owner", cx))
            .unwrap_or_else(|| default_schema.clone());
        let sid = self.selected_i64("sid", 123, cx);
        let serial = self.selected_i64("serial#", 45678, cx);
        let sql_id = self
            .selected_cell_str("sql_id", cx)
            .unwrap_or_else(|| "REPLACE_SQL_ID".to_string());
        let tablespace = self
            .selected_cell_str("tablespace_name", cx)
            .unwrap_or_else(|| "USERS".to_string());
        let table_name = self
            .selected_cell_str("table_name", cx)
            .or_else(|| self.selected_cell_str("segment_name", cx))
            .unwrap_or_else(|| "TARGET_TABLE".to_string());
        let obj_type = self
            .selected_cell_str("object_type", cx)
            .unwrap_or_else(|| "PACKAGE BODY".to_string());
        let obj_name = self
            .selected_cell_str("object_name", cx)
            .or_else(|| self.selected_cell_str("name", cx))
            .unwrap_or_else(|| "PKG_NAME".to_string());
        let job_name = self
            .selected_cell_str("job_name", cx)
            .unwrap_or_else(|| "NIGHTLY_JOB".to_string());
        let param_name = self
            .selected_cell_str("name", cx)
            .unwrap_or_else(|| "open_cursors".to_string());
        let pdb_name = self
            .selected_cell_str("name", cx)
            .unwrap_or_else(|| "ORCLPDB1".to_string());
        let mview_name = self
            .selected_cell_str("mview_name", cx)
            .unwrap_or_else(|| "MV_SALES_SUMMARY".to_string());
        let partition_name = self
            .selected_cell_str("partition_name", cx)
            .unwrap_or_else(|| "P_2026_Q1".to_string());

        let mut buttons: Vec<gpui::AnyElement> = Vec::new();

        let make_btn = |id: &'static str,
                        key: &'static str,
                        sql: String,
                        cx: &mut gpui::Context<Self>|
         -> gpui::AnyElement {
            let label = crate::localization::text(key);
            Button::new(id)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.script_to_editor(sql.clone(), cx);
                }))
                .into_any_element()
        };

        match self.tab {
            OracleStudioTab::HealthCheck => {
                buttons.push(make_btn(
                    "ora-act-compile-all",
                    "oracle_studio.actions.compile_schema",
                    oracle_enterprise::script_compile_schema(&owner, 4),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-gather-stats",
                    "oracle_studio.actions.gather_stats",
                    oracle_enterprise::script_gather_table_stats(&owner, &table_name),
                    cx,
                ));
            }
            OracleStudioTab::Sessions => {
                buttons.push(make_btn(
                    "ora-act-kill-session",
                    "oracle_studio.actions.kill_session",
                    oracle_enterprise::script_kill_session(sid, serial, true),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-trace-on",
                    "oracle_studio.actions.enable_trace",
                    oracle_enterprise::script_session_trace(sid, serial, true),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-trace-off",
                    "oracle_studio.actions.disable_trace",
                    oracle_enterprise::script_session_trace(sid, serial, false),
                    cx,
                ));
            }
            OracleStudioTab::Storage => {
                buttons.push(make_btn(
                    "ora-act-add-datafile",
                    "oracle_studio.actions.add_datafile",
                    oracle_enterprise::script_add_datafile(&tablespace, 512, 4096),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-segment-advisor",
                    "oracle_studio.actions.segment_advisor",
                    oracle_enterprise::script_segment_advisor(&owner, &table_name),
                    cx,
                ));
            }
            OracleStudioTab::PerformanceAwr => {
                buttons.push(make_btn(
                    "ora-act-awr-report",
                    "oracle_studio.actions.awr_report",
                    oracle_enterprise::script_awr_snapshot_and_report(),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-awr-diff-spm",
                    "oracle_studio.actions.awr_diff_spm",
                    oracle_enterprise::script_awr_diff_and_spm_evolve(),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-sql-tune",
                    "oracle_studio.actions.sql_tuning_advisor",
                    oracle_enterprise::script_sql_tuning_advisor(&sql_id),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-pin-pkg",
                    "oracle_studio.actions.pin_shared_pool",
                    oracle_enterprise::script_pin_shared_pool_object(&owner, &obj_name),
                    cx,
                ));
            }
            OracleStudioTab::InvalidObjects => {
                buttons.push(make_btn(
                    "ora-act-compile-schema",
                    "oracle_studio.actions.compile_schema",
                    oracle_enterprise::script_compile_schema(&owner, 4),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-compile-one",
                    "oracle_studio.actions.compile_object",
                    oracle_enterprise::script_compile_object(&owner, &obj_type, &obj_name),
                    cx,
                ));
            }
            // The outline carries its own Test script button.
            OracleStudioTab::PlsqlSource => {}
            OracleStudioTab::SchedulerJobs => {
                buttons.push(make_btn(
                    "ora-act-job-create",
                    "oracle_studio.actions.create_job",
                    oracle_enterprise::script_scheduler_job_action(&owner, &job_name, "CREATE"),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-job-run",
                    "oracle_studio.actions.run_job",
                    oracle_enterprise::script_scheduler_job_action(&owner, &job_name, "RUN"),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-job-stop",
                    "oracle_studio.actions.stop_job",
                    oracle_enterprise::script_scheduler_job_action(&owner, &job_name, "STOP"),
                    cx,
                ));
            }
            OracleStudioTab::DataPumpLoader => {
                buttons.push(make_btn(
                    "ora-act-expdp",
                    "oracle_studio.actions.datapump_export",
                    oracle_enterprise::script_datapump(&DataPumpSpec {
                        export: true,
                        directory: "DATA_PUMP_DIR".into(),
                        dumpfile: format!("{}_%U.dmp", default_schema.to_ascii_lowercase()),
                        logfile: format!("{}_exp.log", default_schema.to_ascii_lowercase()),
                        schemas: vec![default_schema.clone()],
                        parallel: 4,
                        compression: true,
                        flashback_time_systimestamp: true,
                        remap_schema: None,
                    }),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-impdp",
                    "oracle_studio.actions.datapump_import",
                    oracle_enterprise::script_datapump(&DataPumpSpec {
                        export: false,
                        directory: "DATA_PUMP_DIR".into(),
                        dumpfile: format!("{}_%U.dmp", default_schema.to_ascii_lowercase()),
                        logfile: format!("{}_imp.log", default_schema.to_ascii_lowercase()),
                        schemas: vec![default_schema.clone()],
                        parallel: 4,
                        compression: false,
                        flashback_time_systimestamp: false,
                        remap_schema: Some((
                            default_schema.clone(),
                            format!("{default_schema}_RESTORE"),
                        )),
                    }),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-sqlldr",
                    "oracle_studio.actions.sqlldr_control",
                    oracle_enterprise::script_sqlldr_control_file(
                        &owner,
                        &table_name,
                        &["ID", "NAME", "CREATED_AT"],
                        true,
                    ),
                    cx,
                ));
            }
            OracleStudioTab::ParametersMemory => {
                buttons.push(make_btn(
                    "ora-act-alter-param",
                    "oracle_studio.actions.alter_parameter",
                    oracle_enterprise::script_alter_system_parameter(&param_name, "500", "BOTH"),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-switch-log",
                    "oracle_studio.actions.switch_logfile",
                    "ALTER SYSTEM SWITCH LOGFILE;\n".to_string(),
                    cx,
                ));
            }
            OracleStudioTab::DatabaseObjects => {
                buttons.push(make_btn(
                    "ora-act-export-ddl",
                    "oracle_studio.actions.export_schema_ddl",
                    oracle_enterprise::script_dbms_metadata_schema_export(&owner),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-pdb-open",
                    "oracle_studio.actions.open_pdb",
                    oracle_enterprise::script_pdb_lifecycle(&pdb_name, true),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-flashback",
                    "oracle_studio.actions.flashback_table",
                    oracle_enterprise::script_flashback_drop(&obj_name),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-purge-bin",
                    "oracle_studio.actions.purge_recyclebin",
                    "PURGE RECYCLEBIN;\n".to_string(),
                    cx,
                ));
            }
            OracleStudioTab::BackupRecovery => {
                buttons.push(make_btn(
                    "ora-act-rman-backup",
                    "oracle_studio.actions.rman_backup",
                    oracle_enterprise::script_rman_backup(0),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-restore-point",
                    "oracle_studio.actions.restore_point",
                    oracle_enterprise::script_restore_point("BEFORE_DEPLOY"),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-logminer",
                    "oracle_studio.actions.logminer",
                    oracle_enterprise::script_logminer_session(1),
                    cx,
                ));
            }
            OracleStudioTab::DataGuardRac => {
                buttons.push(make_btn(
                    "ora-act-dg-broker",
                    "oracle_studio.actions.dg_broker",
                    oracle_enterprise::script_dataguard_switchover("STBY_DB"),
                    cx,
                ));
            }
            OracleStudioTab::SecurityAudit => {
                buttons.push(make_btn(
                    "ora-act-unified-audit",
                    "oracle_studio.actions.unified_audit",
                    oracle_enterprise::script_unified_audit_policy("SQLLY_PRIV_AUDIT", &owner),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-vpd-policy",
                    "oracle_studio.actions.vpd_policy",
                    oracle_enterprise::script_vpd_policy(&owner, &table_name, "TENANT_POLICY"),
                    cx,
                ));
            }
            OracleStudioTab::PartitioningMviews => {
                buttons.push(make_btn(
                    "ora-act-part-maint",
                    "oracle_studio.actions.partition_maint",
                    oracle_enterprise::script_partition_maintenance(
                        &owner,
                        &table_name,
                        &partition_name,
                    ),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-mv-refresh",
                    "oracle_studio.actions.mview_refresh",
                    oracle_enterprise::script_refresh_mview(&owner, &mview_name),
                    cx,
                ));
            }
            OracleStudioTab::PlsqlProfiler => {
                buttons.push(make_btn(
                    "ora-act-hprof",
                    "oracle_studio.actions.hprof_session",
                    oracle_enterprise::script_hprof_profile("HPROF_DIR", "sqlly_profile.trc"),
                    cx,
                ));
                buttons.push(make_btn(
                    "ora-act-utplsql",
                    "oracle_studio.actions.utplsql_run",
                    oracle_enterprise::script_utplsql_run_and_scaffold(&owner),
                    cx,
                ));
            }
            OracleStudioTab::AqResourceFlashback => {
                buttons.push(make_btn(
                    "ora-act-flashback-query",
                    "oracle_studio.actions.flashback_query",
                    oracle_enterprise::script_flashback_query(&owner, &table_name, 15),
                    cx,
                ));
            }
        }

        // Always offer "Open Telemetry Query in Editor" so DBAs can customize any view.
        if let Some(sql) = self.subview.query_sql() {
            buttons.push(make_btn(
                "ora-act-open-sql",
                "oracle_studio.actions.open_query_sql",
                format!("{sql};\n"),
                cx,
            ));
        }

        buttons
    }
}

impl gpui::Focusable for OracleEnterpriseStudioPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for OracleEnterpriseStudioPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let active_tab = self.tab;
        let active_subview = self.subview;

        // Primary workspace tab strip
        let tab_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s(4.0)))
            .children(
                OracleStudioTab::ALL
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(idx, tab)| {
                        let selected = tab == active_tab;
                        let bg = if selected {
                            Theme::accent()
                        } else {
                            Theme::panel_bg()
                        };
                        let fg = if selected { Theme::bg() } else { Theme::text() };
                        div()
                            .id(("ora-studio-tab", idx))
                            .cursor_pointer()
                            .px(px(s(10.0)))
                            .py(px(s(5.0)))
                            .rounded(px(s(5.0)))
                            .bg(bg)
                            .text_color(fg)
                            .text_size(px(Theme::font_size_ratio(0.87)))
                            .child(crate::localization::text(tab.i18n_key()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.switch_tab(tab, cx);
                            }))
                    }),
            );

        // Secondary sub-view selector + Refresh + action strip
        let subview_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(s(8.0)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s(4.0)))
                    .children(visible_subviews(active_tab).enumerate().map(|(idx, sv)| {
                        let selected = sv == active_subview;
                        div()
                            .id(("ora-studio-subview", idx))
                            .cursor_pointer()
                            .px(px(s(8.0)))
                            .py(px(s(3.0)))
                            .rounded(px(s(4.0)))
                            .border_1()
                            .border_color(if selected {
                                Theme::accent()
                            } else {
                                Theme::border()
                            })
                            .bg(if selected {
                                Theme::panel_bg()
                            } else {
                                Theme::bg()
                            })
                            .text_color(Theme::text())
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .child(crate::localization::text(sv.i18n_key()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.switch_subview(sv, cx);
                            }))
                    })),
            )
            .child(
                Button::new("ora-studio-refresh")
                    .label(crate::localization::text("oracle_studio.refresh"))
                    .disabled(self.refresh_in_flight || active_subview.query_sql().is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );

        let actions_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .children(self.action_buttons(cx));

        let body: gpui::AnyElement = if self.loading && self.grid.is_none() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size()))
                .child(crate::localization::text("oracle_studio.loading"))
                .into_any_element()
        } else if let Some(err) = &self.error {
            div()
                .flex_1()
                .p(px(s(12.0)))
                .rounded(px(s(6.0)))
                .bg(Theme::panel_bg())
                .border_1()
                .border_color(Theme::border())
                .text_color(Theme::error())
                .text_size(px(Theme::font_size_ratio(0.9)))
                .child(err.clone())
                .into_any_element()
        } else if let Some(grid) = &self.grid {
            div()
                .flex_1()
                .min_h(px(0.0))
                .overflow_hidden()
                .child(grid.clone())
                .into_any_element()
        } else {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size()))
                .child(crate::localization::text("oracle_studio.empty"))
                .into_any_element()
        };

        let body = self.custom_body(body);

        let capped = active_subview == OracleStudioSubView::PlsqlOutline
            && self.row_count >= MAX_LISTED_OBJECTS;
        let count = self.row_count.to_string();
        let status_text = active_subview.query_sql().map(|_| {
            if capped {
                crate::localization::format(
                    "oracle_studio.outline.list_limit",
                    &[("count", &count)],
                )
            } else {
                crate::localization::format("oracle_studio.row_count", &[("count", &count)])
            }
        });

        let title = crate::localization::format(
            "oracle_studio.window_title",
            &[("connection", &self.context.profile.name)],
        );

        let content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .gap(px(s(8.0)))
            .p(px(s(12.0)))
            .child(tab_row)
            .child(subview_row)
            .child(actions_row)
            .child(body)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_color(Theme::text_dim())
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .children(status_text),
            );

        let scope = self.context.profile.id.0;
        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new(
            format!("oracle-enterprise-studio-pane-{scope}"),
            |this: &mut Self| &mut this.frame,
        )
        .title(title)
        .is_modal(false)
        .easy_close(true)
        .key_context("OracleEnterpriseStudioPane")
        .track_focus(&focus_handle)
        .bare_body()
        .windowed(self.windowed)
        .on_close(|this, window, cx| this.close(window, cx))
        .child(content);

        if !self.windowed {
            dialog = dialog.detachable(|this, _window, cx| this.pop_out(cx));
        }

        dialog.build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tab_and_view_has_a_label() {
        for tab in OracleStudioTab::ALL {
            let keys = std::iter::once(tab.i18n_key())
                .chain(tab.subviews().iter().map(|view| view.i18n_key()));
            for key in keys {
                let label = crate::localization::text(key);
                assert!(!label.is_empty() && label != key, "{key} has no label");
                assert!(!label.contains('{'), "{key} takes no arguments");
            }
        }
        let shown: Vec<_> = OracleStudioTab::ALL
            .iter()
            .flat_map(|tab| visible_subviews(*tab))
            .collect();
        assert!(shown.contains(&OracleStudioSubView::PlsqlOutline));
        assert!(shown.contains(&OracleStudioSubView::TraceAnalyzer));
    }

    /// Picking an object in the list hands it to the outline, and the trace
    /// analyzer shows without any query.
    #[gpui::test]
    fn source_and_trace_views_replace_the_single_grid(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let context =
            crate::tool_dialog::unreachable_tool_context(sqlly_core::DatabaseType::Oracle);
        let (pane, cx) = cx.add_window_view(|_, cx| {
            OracleEnterpriseStudioPane::new(context, OracleStudioTab::PlsqlSource, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.0), px(900.0)));
        cx.run_until_parked();
        pane.update(cx, |pane, cx| {
            let column = |name: &str| ResultColumn {
                name: name.into(),
                data_type: "varchar".into(),
                nullable: true,
            };
            pane.refresh_generation += 1;
            pane.loading = false;
            pane.error = None;
            pane.columns = ["OWNER", "OBJECT_NAME", "OBJECT_TYPE"].map(column).to_vec();
            pane.rows = (0..5)
                .map(|n| {
                    vec![
                        CellValue::String("HR".into()),
                        CellValue::String(format!("PKG{n}")),
                        CellValue::String("PACKAGE".into()),
                    ]
                })
                .collect();
            let set = crate::tool_dialog::ToolQuerySet {
                columns: pane.columns.clone(),
                rows: pane.rows.clone(),
            };
            pane.grid = crate::tool_dialog::build_result_grid(&set, cx);
            pane.watch_object_list(cx);
            cx.notify();
        });
        cx.run_until_parked();
        pane.update(cx, |pane, cx| {
            let grid = pane.grid.clone().expect("object list");
            crate::tool_dialog::assert_grid_shows_rows(&grid, 5, "PL/SQL objects", cx);
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, cx| {
                state.selection = sqlly_datatable::Selection::Row(2);
                cx.notify();
            });
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, cx| {
            let shown = pane.source_view.read(cx).shown_object();
            assert_eq!(shown.map(|o| o.name.as_str()), Some("PKG2"));
        });

        pane.update(cx, |pane, cx| {
            pane.switch_tab(OracleStudioTab::PerformanceAwr, cx);
            pane.switch_subview(OracleStudioSubView::TraceAnalyzer, cx);
            assert!(!pane.loading && !pane.refresh_in_flight && pane.error.is_none());
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ora-trace-view").is_some());
    }
}
