//! ClickHouse Health Doctor GPUI pane — read-only cluster and MergeTree health
//! diagnostics over `system.*` views, with baseline diffing across scans,
//! master-detail finding evidence, transparent collector check status, and
//! optionally redacted Markdown / JSON / HTML report exports.
//!
//! Safety contract: scans run strictly read-only queries (`/* sqlly:health */`)
//! via [`sqlly_services::admin::clickhouse_health::scan_with_executor`].
//! Remediation SQL is never executed automatically; operators review it in a
//! query tab via [`ToolDialogEvent::ScriptToEditorForProfile`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    AnyElement, ClipboardItem, Entity, EventEmitter, FocusHandle, Hsla, IntoElement, Render,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::Services;
use sqlly_services::admin::clickhouse_health::{
    CheckStatus, EvidenceTable, ExecutorHealthRunner, FindingConfidence, HEALTH_MARKER,
    HealthFinding, HealthQueryRunner as _, HealthReport, HealthReportDiff, HealthScanConfig,
    RedactOptions, RemediationRisk, ReportEnvelope, ReportScope, RuleResult, Severity,
    compare_reports, scan_with_executor,
};

use crate::app::StatusLevel;
use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;
use crate::tool_dialog::{AdminToolLink, ToolDialogContext, ToolDialogEvent, ToolQuerySet};

impl EventEmitter<ToolDialogEvent> for ClickHouseHealthDoctorPane {}

const DIALOG_WIDTH: f32 = 1060.0;
const DIALOG_HEIGHT: f32 = 700.0;

/// Active view tab inside ClickHouse Health Doctor (persisted as an enum, never
/// branched on translated labels).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DoctorTab {
    #[default]
    Findings,
    Checks,
}

/// Supported portable export formats for [`ReportEnvelope`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportExportFormat {
    Markdown,
    Json,
    Html,
}

impl ReportExportFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Markdown => "Markdown",
            Self::Json => "JSON",
            Self::Html => "HTML",
        }
    }
}

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn pane_title(connection: &str) -> String {
    let title = crate::localization::text("clickhouse_health.title");
    let conn = connection.trim();
    if conn.is_empty() {
        title
    } else {
        format!("{title} — {conn}")
    }
}

fn scanning_label_text() -> String {
    crate::localization::text("clickhouse_health.scanning_button")
}

/// Localized label for a [`Severity`] level.
pub fn severity_label(severity: Severity) -> String {
    match severity {
        Severity::Healthy => crate::localization::text("clickhouse_health.severity_healthy"),
        Severity::Warning => crate::localization::text("clickhouse_health.severity_warning"),
        Severity::Critical => crate::localization::text("clickhouse_health.severity_critical"),
        Severity::Unknown => crate::localization::text("clickhouse_health.severity_unknown"),
    }
}

fn severity_color(severity: Severity) -> Hsla {
    match severity {
        Severity::Critical => Theme::error(),
        Severity::Warning => Theme::warning(),
        Severity::Healthy => Theme::success(),
        Severity::Unknown => Theme::text_dim(),
    }
}

/// Localized status text for a [`CheckStatus`] row in the Collector Checks tab.
pub fn check_status_label(status: CheckStatus) -> String {
    match status {
        CheckStatus::Ok => severity_label(Severity::Healthy),
        CheckStatus::Warning => severity_label(Severity::Warning),
        CheckStatus::Critical => severity_label(Severity::Critical),
        CheckStatus::Unsupported => "UNSUPPORTED".to_string(),
        CheckStatus::PermissionDenied => "PERMISSION DENIED".to_string(),
        CheckStatus::Skipped => "SKIPPED".to_string(),
        CheckStatus::Unknown => severity_label(Severity::Unknown),
    }
}

pub fn confidence_label(confidence: FindingConfidence) -> &'static str {
    match confidence {
        FindingConfidence::High => "High",
        FindingConfidence::Medium => "Medium",
        FindingConfidence::Low => "Low",
    }
}

pub fn remediation_risk_label(risk: RemediationRisk) -> &'static str {
    match risk {
        RemediationRisk::ReadOnly => "Read-only",
        RemediationRisk::Low => "Low",
        RemediationRisk::Moderate => "Moderate",
        RemediationRisk::High => "High",
    }
}

fn text_col(name: String) -> ResultColumn {
    ResultColumn {
        name,
        data_type: "varchar".to_string(),
        nullable: false,
    }
}

/// Build the [`ToolQuerySet`] backing the Findings `SqllyDataTable`.
pub fn build_findings_query_set(findings: &[HealthFinding]) -> ToolQuerySet {
    let columns = vec![
        text_col(crate::localization::text("clickhouse_health.col_severity")),
        text_col(crate::localization::text("clickhouse_health.col_rule")),
        text_col(crate::localization::text("clickhouse_health.col_target")),
        text_col(crate::localization::text("clickhouse_health.col_measured")),
        text_col(crate::localization::text("clickhouse_health.col_threshold")),
        text_col(crate::localization::text(
            "clickhouse_health.col_confidence",
        )),
        text_col(crate::localization::text("clickhouse_health.col_risk")),
    ];
    let rows = findings
        .iter()
        .map(|f| {
            vec![
                CellValue::String(severity_label(f.severity)),
                CellValue::String(f.rule_id.clone()),
                CellValue::String(f.target.clone()),
                CellValue::String(f.measured.clone()),
                CellValue::String(f.threshold.clone()),
                CellValue::String(confidence_label(f.confidence).to_string()),
                CellValue::String(remediation_risk_label(f.remediation_risk).to_string()),
            ]
        })
        .collect();
    ToolQuerySet { columns, rows }
}

/// Transparently format a rule's summary and any skip/permission/error note.
pub fn check_detail_note(check: &RuleResult) -> String {
    match (
        check.summary.trim().is_empty(),
        check.reason.as_deref().map(str::trim),
    ) {
        (false, Some(reason)) if !reason.is_empty() && reason != check.summary.trim() => {
            format!("{} — {reason}", check.summary.trim())
        }
        (false, _) => check.summary.trim().to_string(),
        (true, Some(reason)) if !reason.is_empty() => reason.to_string(),
        (true, _) => "—".to_string(),
    }
}

/// Build the [`ToolQuerySet`] backing the Collector Checks `SqllyDataTable`.
pub fn build_checks_query_set(checks: &[RuleResult]) -> ToolQuerySet {
    let columns = vec![
        text_col(crate::localization::text(
            "clickhouse_health.col_check_name",
        )),
        text_col(crate::localization::text(
            "clickhouse_health.col_check_status",
        )),
        text_col(crate::localization::text(
            "clickhouse_health.col_check_note",
        )),
    ];
    let rows = checks
        .iter()
        .map(|check| {
            let name = if check.title.trim().is_empty() {
                check.rule_id.clone()
            } else {
                format!("{} ({})", check.title.trim(), check.rule_id)
            };
            vec![
                CellValue::String(name),
                CellValue::String(check_status_label(check.status)),
                CellValue::String(check_detail_note(check)),
            ]
        })
        .collect();
    ToolQuerySet { columns, rows }
}

/// Build the [`ToolQuerySet`] backing a selected finding's sample evidence grid.
pub fn build_evidence_query_set(evidence: &EvidenceTable) -> ToolQuerySet {
    let col_count = evidence.columns.len();
    let columns = evidence.columns.iter().cloned().map(text_col).collect();
    let rows = evidence
        .rows
        .iter()
        .map(|row| {
            let mut cells: Vec<CellValue> = row
                .iter()
                .take(col_count)
                .cloned()
                .map(CellValue::String)
                .collect();
            while cells.len() < col_count {
                cells.push(CellValue::Null);
            }
            cells
        })
        .collect();
    ToolQuerySet { columns, rows }
}

/// Localized diff summary banner when re-scanning within the same session.
pub fn format_diff_banner(diff: &HealthReportDiff) -> String {
    crate::localization::format(
        "clickhouse_health.summary_diff_line",
        &[
            ("resolved", &diff.resolved.len().to_string()),
            ("new_count", &diff.new_findings.len().to_string()),
            ("worsened", &diff.worsened.len().to_string()),
            ("improved", &diff.improved.len().to_string()),
        ],
    )
}

/// Assemble and format a portable [`ReportEnvelope`] in the requested format.
pub fn format_report_export(
    report: &HealthReport,
    format: ReportExportFormat,
    redact_exports: bool,
    server_version: Option<&str>,
    deployment: Option<&str>,
    database_scope: &str,
    cluster_scope: &str,
) -> String {
    let envelope = ReportEnvelope::new(
        report.clone(),
        server_version.and_then(non_empty_trimmed),
        deployment.and_then(non_empty_trimmed),
        ReportScope {
            database: non_empty_trimmed(database_scope),
            cluster: non_empty_trimmed(cluster_scope),
        },
    );
    let redact = RedactOptions {
        redact_sql_literals: redact_exports,
        redact_identifiers: redact_exports,
    };
    match format {
        ReportExportFormat::Markdown => envelope.to_markdown(&redact),
        ReportExportFormat::Json => envelope.to_json_pretty(&redact),
        ReportExportFormat::Html => envelope.to_html(&redact),
    }
}

async fn execute_health_scan_job(
    services: &Services,
    profile: &ConnectionProfile,
    config: &HealthScanConfig,
) -> (HealthReport, Option<String>) {
    let version = if config
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        None
    } else {
        let runner = ExecutorHealthRunner::new(services.queries.as_ref(), profile);
        runner
            .query(&format!("{HEALTH_MARKER} SELECT version()"))
            .await
            .ok()
            .and_then(|rows| match rows.first()?.first()? {
                CellValue::String(s) => non_empty_trimmed(s),
                _ => None,
            })
    };
    let report = scan_with_executor(services.queries.as_ref(), profile, config).await;
    (report, version)
}

async fn run_scan_on_background(
    services: Services,
    profile: ConnectionProfile,
    config: HealthScanConfig,
) -> Option<(HealthReport, Option<String>)> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(crate::tokio_handle().block_on(execute_health_scan_job(&services, &profile, &config)))
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::tokio_handle()
            .spawn(async move { execute_health_scan_job(&services, &profile, &config).await })
            .await
            .ok()
    }
}

pub struct ClickHouseHealthDoctorPane {
    context: ToolDialogContext,
    database_value: String,
    database_input: Option<Entity<InputState>>,
    database_sync_pending: bool,
    cluster_value: String,
    cluster_input: Option<Entity<InputState>>,
    cluster_sync_pending: bool,
    suppress_input_echo: bool,
    _input_subscriptions: Vec<Subscription>,

    redact_exports: bool,
    active_tab: DoctorTab,

    scanning: bool,
    cancel_flag: Option<Arc<AtomicBool>>,
    generation: u64,

    previous_report: Option<HealthReport>,
    current_report: Option<HealthReport>,
    diff: Option<HealthReportDiff>,
    server_version: Option<String>,

    findings_grid: Option<Entity<SqllyDataTable>>,
    _findings_selection_sub: Option<Subscription>,
    checks_grid: Option<Entity<SqllyDataTable>>,
    evidence_grid: Option<Entity<SqllyDataTable>>,
    selected_finding_idx: usize,
    chrome_revision: u64,

    status_note: Option<String>,
    focus_handle: FocusHandle,
    frame: DialogFrame,
    windowed: bool,
}

impl ClickHouseHealthDoctorPane {
    pub fn new(
        context: ToolDialogContext,
        initial_database: Option<String>,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let database_value = initial_database
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_default();
        let mut this = Self {
            context,
            database_value,
            database_input: None,
            database_sync_pending: false,
            cluster_value: String::new(),
            cluster_input: None,
            cluster_sync_pending: false,
            suppress_input_echo: false,
            _input_subscriptions: Vec::new(),

            redact_exports: true,
            active_tab: DoctorTab::Findings,

            scanning: false,
            cancel_flag: None,
            generation: 0,

            previous_report: None,
            current_report: None,
            diff: None,
            server_version: None,

            findings_grid: None,
            _findings_selection_sub: None,
            checks_grid: None,
            evidence_grid: None,
            selected_finding_idx: 0,
            chrome_revision: crate::localization::chrome_revision(),

            status_note: None,
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(DIALOG_WIDTH), Theme::scaled(DIALOG_HEIGHT)),
            windowed: false,
        };
        this.start_scan(cx);
        this
    }

    /// Point an open Health Doctor pane at another connection or database scope.
    pub fn retarget(
        &mut self,
        context: ToolDialogContext,
        initial_database: Option<String>,
        cx: &mut gpui::Context<Self>,
    ) {
        if let Some(cancel) = self.cancel_flag.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.context = context;
        self.database_value = initial_database
            .as_deref()
            .and_then(non_empty_trimmed)
            .unwrap_or_default();
        self.database_sync_pending = true;
        self.cluster_value.clear();
        self.cluster_sync_pending = true;
        self.previous_report = None;
        self.current_report = None;
        self.diff = None;
        self.server_version = None;
        self.findings_grid = None;
        self._findings_selection_sub = None;
        self.checks_grid = None;
        self.evidence_grid = None;
        self.selected_finding_idx = 0;
        self.status_note = None;
        self.start_scan(cx);
    }

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.database_input.is_none() {
            let initial = self.database_value.clone();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(
                        window,
                        cx,
                        "clickhouse_health.scope_database_placeholder",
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
                    InputEvent::PressEnter { .. } if !this.scanning => {
                        this.start_scan(cx);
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

        if self.cluster_input.is_none() {
            let initial = self.cluster_value.clone();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(
                        window,
                        cx,
                        "clickhouse_health.scope_cluster_placeholder",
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
                        if this.cluster_value != next {
                            this.cluster_value = next;
                            cx.notify();
                        }
                    }
                    InputEvent::PressEnter { .. } if !this.scanning => {
                        this.start_scan(cx);
                    }
                    _ => {}
                },
            );
            self.cluster_input = Some(input);
            self.cluster_sync_pending = false;
            self._input_subscriptions.push(sub);
        } else if self.cluster_sync_pending {
            self.cluster_sync_pending = false;
            if let Some(input) = self.cluster_input.clone() {
                let value = self.cluster_value.clone();
                self.suppress_input_echo = true;
                input.update(cx, |state, cx| state.set_value(value, window, cx));
                self.suppress_input_echo = false;
            }
        }
    }

    fn start_scan(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(prev_cancel) = self.cancel_flag.take() {
            prev_cancel.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(cancel.clone());
        self.scanning = true;
        self.status_note = None;
        self.generation += 1;
        let generation = self.generation;

        let config = HealthScanConfig {
            database: non_empty_trimmed(&self.database_value),
            cluster: non_empty_trimmed(&self.cluster_value),
            cancel: Some(cancel),
            ..HealthScanConfig::default()
        };
        let services = self.context.services.clone();
        let profile = self.context.profile.clone();

        let task = cx.background_spawn(run_scan_on_background(services, profile, config));
        cx.spawn(async move |this, cx| {
            if let Some((report, version)) = task.await {
                this.update(cx, |this, cx| {
                    this.apply_scan_outcome(generation, report, version, cx);
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
    }

    fn cancel_scan(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(cancel) = self.cancel_flag.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.scanning = false;
        self.generation += 1;
        cx.notify();
    }

    fn apply_scan_outcome(
        &mut self,
        generation: u64,
        report: HealthReport,
        version: Option<String>,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.generation != generation {
            return;
        }
        self.scanning = false;
        self.cancel_flag = None;
        if let Some(ver) = version {
            self.server_version = Some(ver);
        }
        if let Some(prev) = self.current_report.take() {
            self.diff = Some(compare_reports(&prev, &report));
            self.previous_report = Some(prev);
        } else {
            self.diff = None;
        }
        self.current_report = Some(report);
        self.selected_finding_idx = 0;
        self.rebuild_grids(cx);
        cx.notify();
    }

    fn rebuild_grids(&mut self, cx: &mut gpui::Context<Self>) {
        self.chrome_revision = crate::localization::chrome_revision();
        let Some(report) = self.current_report.as_ref() else {
            self.findings_grid = None;
            self._findings_selection_sub = None;
            self.checks_grid = None;
            self.evidence_grid = None;
            return;
        };

        let checks_set = build_checks_query_set(&report.checks);
        self.checks_grid = crate::tool_dialog::build_result_grid(&checks_set, cx);

        if report.findings.is_empty() {
            self.findings_grid = None;
            self._findings_selection_sub = None;
            self.evidence_grid = None;
            return;
        }

        let findings_set = build_findings_query_set(&report.findings);
        let grid = crate::tool_dialog::build_result_grid(&findings_set, cx);
        self._findings_selection_sub = grid.as_ref().map(|grid_entity| {
            let state = grid_entity.read(cx).state.clone();
            let observed_grid = grid_entity.clone();
            cx.observe(&state, move |this, _, cx| {
                let row = crate::tool_dialog::selected_source_row(&observed_grid, cx).unwrap_or(0);
                if row != this.selected_finding_idx {
                    this.selected_finding_idx = row;
                    this.rebuild_evidence_grid(cx);
                    cx.notify();
                }
            })
        });
        self.findings_grid = grid;
        self.rebuild_evidence_grid(cx);
    }

    fn rebuild_evidence_grid(&mut self, cx: &mut gpui::App) {
        let evidence = self
            .selected_finding(cx)
            .and_then(|finding| finding.evidence.as_ref())
            .filter(|ev| !ev.columns.is_empty());
        self.evidence_grid = evidence.and_then(|ev| {
            let set = build_evidence_query_set(ev);
            crate::tool_dialog::build_result_grid(&set, cx)
        });
    }

    fn selected_finding(&self, cx: &gpui::App) -> Option<&HealthFinding> {
        let report = self.current_report.as_ref()?;
        if report.findings.is_empty() {
            return None;
        }
        let idx = self
            .findings_grid
            .as_ref()
            .and_then(|grid| crate::tool_dialog::selected_source_row(grid, cx))
            .unwrap_or(self.selected_finding_idx)
            .min(report.findings.len() - 1);
        report.findings.get(idx)
    }

    fn export_report(&mut self, format: ReportExportFormat, cx: &mut gpui::Context<Self>) {
        let Some(report) = self.current_report.as_ref() else {
            return;
        };
        let rendered = format_report_export(
            report,
            format,
            self.redact_exports,
            self.server_version.as_deref(),
            Some(&self.context.profile.name),
            &self.database_value,
            &self.cluster_value,
        );
        cx.write_to_clipboard(ClipboardItem::new_string(rendered));
        let message = crate::localization::format(
            "clickhouse_health.report_copied_status",
            &[("format", format.label())],
        );
        self.status_note = Some(message.clone());
        cx.emit(ToolDialogEvent::Status {
            level: StatusLevel::Info,
            message,
        });
        cx.notify();
    }

    fn script_selected_finding(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(sql) = self
            .selected_finding(cx)
            .map(|f| f.sql.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        cx.emit(ToolDialogEvent::ScriptToEditorForProfile {
            sql,
            profile: Box::new(self.context.profile.clone()),
        });
        if !self.windowed {
            cx.emit(ToolDialogEvent::Close);
        }
        cx.notify();
    }

    fn copy_selected_sql(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(sql) = self
            .selected_finding(cx)
            .map(|f| f.sql.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(sql));
        cx.notify();
    }

    fn open_storage_studio(&mut self, cx: &mut gpui::Context<Self>) {
        cx.emit(ToolDialogEvent::OpenTool(
            AdminToolLink::ClickHouseStorageStudio,
        ));
    }

    fn close(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if let Some(cancel) = self.cancel_flag.take() {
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

    fn render_summary_card(label: String, value: String, value_color: Hsla) -> AnyElement {
        let s = Theme::scaled;
        div()
            .flex_1()
            .min_w(px(s(120.0)))
            .px(px(s(10.0)))
            .py(px(s(6.0)))
            .bg(Theme::panel_bg())
            .border_1()
            .border_color(Theme::border())
            .rounded(px(s(6.0)))
            .flex()
            .flex_col()
            .gap(px(s(2.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.76)))
                    .text_color(Theme::text_dim())
                    .child(label),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.98)))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(value_color)
                    .child(value),
            )
            .into_any_element()
    }

    fn render_findings_tab(&self, cx: &mut gpui::Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let Some(report) = self.current_report.as_ref() else {
            return div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(Theme::font_size_ratio(0.9)))
                .text_color(Theme::text_dim())
                .child(scanning_label_text())
                .into_any_element();
        };

        if report.findings.is_empty() {
            let empty_msg = if report.inspected_check_count() == 0 {
                crate::localization::text("clickhouse_health.empty_all_skipped")
            } else {
                crate::localization::text("clickhouse_health.empty_healthy")
            };
            return div()
                .flex_1()
                .min_h(px(0.0))
                .p(px(s(16.0)))
                .border_1()
                .border_color(Theme::border())
                .rounded(px(s(6.0)))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(Theme::font_size_ratio(0.92)))
                .text_color(Theme::text_dim())
                .whitespace_normal()
                .child(empty_msg)
                .into_any_element();
        }

        let top_grid = match &self.findings_grid {
            Some(grid) => div().size_full().child(grid.clone()).into_any_element(),
            None => div().size_full().into_any_element(),
        };

        let detail_pane = match self.selected_finding(cx).cloned() {
            Some(finding) => {
                let has_sql = !finding.sql.trim().is_empty();
                let sql_text = finding.sql.trim().to_string();
                let docs_text = finding.docs.trim().to_string();
                let remediation_text = if docs_text.is_empty() {
                    finding.remediation.clone()
                } else {
                    format!("{} ({docs_text})", finding.remediation)
                };

                let mut detail = div()
                    .id("ch-health-finding-detail")
                    .flex_1()
                    .min_h(px(s(150.0)))
                    .p(px(s(10.0)))
                    .bg(Theme::panel_bg())
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(s(3.0)))
                            .child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.82)))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(Theme::text())
                                    .child(crate::localization::text(
                                        "clickhouse_health.detail_remediation_heading",
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.86)))
                                    .text_color(Theme::text())
                                    .whitespace_normal()
                                    .child(remediation_text),
                            ),
                    );

                if has_sql {
                    detail = detail.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(s(4.0)))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(s(6.0)))
                                    .child(
                                        div()
                                            .text_size(px(Theme::font_size_ratio(0.82)))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(Theme::text())
                                            .child(crate::localization::text(
                                                "clickhouse_health.detail_sql_heading",
                                            )),
                                    )
                                    .child(div().flex_1())
                                    .child(
                                        Button::new("ch-health-copy-sql")
                                            .xsmall()
                                            .label(crate::localization::text(
                                                "clickhouse_health.copy_remediation_button",
                                            ))
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.copy_selected_sql(cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("ch-health-script-sql")
                                            .xsmall()
                                            .primary()
                                            .label(crate::localization::text(
                                                "clickhouse_health.script_remediation_button",
                                            ))
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.script_selected_finding(cx)
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .p(px(s(8.0)))
                                    .bg(Theme::bg())
                                    .border_1()
                                    .border_color(Theme::border())
                                    .rounded(px(s(4.0)))
                                    .font_family(Theme::editor_font_family())
                                    .text_size(px(Theme::font_size_ratio(0.82)))
                                    .text_color(Theme::text())
                                    .whitespace_normal()
                                    .child(sql_text),
                            ),
                    );
                }

                if let Some(ev_grid) = &self.evidence_grid {
                    detail = detail.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(s(4.0)))
                            .child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.82)))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(Theme::text())
                                    .child(crate::localization::text(
                                        "clickhouse_health.detail_evidence_heading",
                                    )),
                            )
                            .child(
                                div()
                                    .h(px(s(130.0)))
                                    .border_1()
                                    .border_color(Theme::border())
                                    .rounded(px(s(4.0)))
                                    .child(ev_grid.clone()),
                            ),
                    );
                }

                detail.into_any_element()
            }
            None => div().into_any_element(),
        };

        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(
                div()
                    .flex_1()
                    .min_h(px(s(150.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .child(top_grid),
            )
            .child(detail_pane)
            .into_any_element()
    }

    fn render_checks_tab(&self) -> AnyElement {
        let s = Theme::scaled;
        match &self.checks_grid {
            Some(grid) => div()
                .flex_1()
                .min_h(px(0.0))
                .border_1()
                .border_color(Theme::border())
                .rounded(px(s(6.0)))
                .child(grid.clone())
                .into_any_element(),
            None => div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(Theme::font_size_ratio(0.9)))
                .text_color(Theme::text_dim())
                .child(scanning_label_text())
                .into_any_element(),
        }
    }
}

impl gpui::Focusable for ClickHouseHealthDoctorPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ClickHouseHealthDoctorPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        self.ensure_inputs(window, cx);
        if self.chrome_revision != crate::localization::chrome_revision() {
            self.rebuild_grids(cx);
        }

        let s = Theme::scaled;
        let focus_handle = self.focus_handle.clone();
        let has_report = self.current_report.is_some();

        let (overall_sev, findings_count, checks_count, ok_checks, skipped_checks) =
            match &self.current_report {
                Some(report) => {
                    let ok = report
                        .checks
                        .iter()
                        .filter(|c| c.status == CheckStatus::Ok)
                        .count();
                    let skipped = report.skipped_checks().len();
                    (
                        report.overall_severity(),
                        report.findings.len(),
                        report.checks.len(),
                        ok,
                        skipped,
                    )
                }
                None => (Severity::Unknown, 0, 0, 0, 0),
            };

        let scan_label = if self.scanning {
            scanning_label_text()
        } else {
            crate::localization::text("clickhouse_health.run_scan_button")
        };

        let mut scope_bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)));
        if let Some(db_input) = &self.database_input {
            scope_bar = scope_bar.child(div().w(px(s(190.0))).child(Input::new(db_input).small()));
        }
        if let Some(cluster_input) = &self.cluster_input {
            scope_bar = scope_bar.child(
                div()
                    .w(px(s(190.0)))
                    .child(Input::new(cluster_input).small()),
            );
        }
        scope_bar = scope_bar
            .child(
                Button::new("ch-health-run-scan")
                    .small()
                    .primary()
                    .label(scan_label)
                    .disabled(self.scanning)
                    .on_click(cx.listener(|this, _, _window, cx| this.start_scan(cx))),
            )
            .child(
                Button::new("ch-health-cancel-scan")
                    .small()
                    .label(crate::localization::text(
                        "clickhouse_health.cancel_scan_button",
                    ))
                    .disabled(!self.scanning)
                    .on_click(cx.listener(|this, _, _window, cx| this.cancel_scan(cx))),
            )
            .child(div().flex_1())
            // Redaction and the three exports wrap as one group: on their own,
            // Export HTML dropped alone onto a second line.
            .child(export_group(
                Checkbox::new("ch-health-redact-exports")
                    .checked(self.redact_exports)
                    .label(crate::localization::text("clickhouse_health.redact_toggle"))
                    .on_click(cx.listener(|this, checked: &bool, _window, cx| {
                        this.redact_exports = *checked;
                        cx.notify();
                    })),
                Button::new("ch-health-export-md")
                    .small()
                    .label(crate::localization::text(
                        "clickhouse_health.export_markdown_button",
                    ))
                    .disabled(!has_report)
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.export_report(ReportExportFormat::Markdown, cx)
                    })),
                Button::new("ch-health-export-json")
                    .small()
                    .label(crate::localization::text(
                        "clickhouse_health.export_json_button",
                    ))
                    .disabled(!has_report)
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.export_report(ReportExportFormat::Json, cx)
                    })),
                Button::new("ch-health-export-html")
                    .small()
                    .label(crate::localization::text(
                        "clickhouse_health.export_html_button",
                    ))
                    .disabled(!has_report)
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.export_report(ReportExportFormat::Html, cx)
                    })),
            ));

        let summary_strip = div()
            .flex()
            .flex_row()
            .gap(px(s(8.0)))
            .child(Self::render_summary_card(
                crate::localization::text("clickhouse_health.summary_overall"),
                severity_label(overall_sev),
                severity_color(overall_sev),
            ))
            .child(Self::render_summary_card(
                crate::localization::text("clickhouse_health.summary_findings"),
                findings_count.to_string(),
                if findings_count > 0 {
                    severity_color(overall_sev)
                } else {
                    Theme::text()
                },
            ))
            .child(Self::render_summary_card(
                crate::localization::text("clickhouse_health.summary_checks_ok"),
                ok_checks.to_string(),
                Theme::text(),
            ))
            .child(Self::render_summary_card(
                crate::localization::text("clickhouse_health.summary_checks_skipped"),
                skipped_checks.to_string(),
                if skipped_checks > 0 {
                    Theme::warning()
                } else {
                    Theme::text_dim()
                },
            ));

        let findings_active = self.active_tab == DoctorTab::Findings;
        let checks_active = self.active_tab == DoctorTab::Checks;
        let tab_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(6.0)))
            .child(
                Button::new("ch-health-tab-findings")
                    .small()
                    .when(findings_active, |b| b.primary())
                    .label(crate::localization::format(
                        "clickhouse_health.tab_findings",
                        &[("count", &findings_count.to_string())],
                    ))
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.active_tab = DoctorTab::Findings;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("ch-health-tab-checks")
                    .small()
                    .when(checks_active, |b| b.primary())
                    .label(crate::localization::format(
                        "clickhouse_health.tab_checks",
                        &[("count", &checks_count.to_string())],
                    ))
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.active_tab = DoctorTab::Checks;
                        cx.notify();
                    })),
            )
            .children(self.status_note.clone().map(|note| {
                div()
                    .ml(px(s(8.0)))
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::text_dim())
                    .child(note)
            }));

        let active_content = match self.active_tab {
            DoctorTab::Findings => self.render_findings_tab(cx),
            DoctorTab::Checks => self.render_checks_tab(),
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
                    .child(crate::localization::text("clickhouse_health.subtitle")),
            )
            .child(scope_bar)
            .child(summary_strip)
            .children(self.diff.as_ref().map(|diff| {
                div()
                    .px(px(s(10.0)))
                    .py(px(s(5.0)))
                    .bg(Theme::panel_bg())
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(5.0)))
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::text())
                    .child(format_diff_banner(diff))
            }))
            .child(tab_bar)
            .child(active_content);

        let mut dialog = Dialog::new("clickhouse-health-doctor", |this: &mut Self| {
            &mut this.frame
        })
        .title(pane_title(&self.context.profile.name))
        .easy_close(true)
        .key_context("ClickHouseHealthDoctorPane")
        .track_focus(&focus_handle)
        .windowed(self.windowed)
        .on_close(|this, window, cx| this.close(window, cx))
        .bare_body()
        .child(body)
        .leading_button(
            Button::new("ch-health-open-storage")
                .label(crate::capabilities::AdminTool::ClickHouseStorageStudio.label())
                .on_click(cx.listener(|this, _, _window, cx| this.open_storage_studio(cx))),
        );
        if !self.windowed {
            dialog = dialog.detachable(|this, _window, cx| this.pop_out(cx));
        }
        dialog.build(self, window, cx)
    }
}

/// The redaction toggle and the export buttons, kept on one line so they wrap
/// together.
fn export_group(redact: Checkbox, markdown: Button, json: Button, html: Button) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(s(6.0)))
        .child(redact)
        .child(markdown)
        .child(json)
        .child(html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::admin::clickhouse_health::{HealthCategory, ScanWindow};

    fn sample_finding(rule_id: &str, target: &str, severity: Severity) -> HealthFinding {
        HealthFinding {
            rule_id: rule_id.to_string(),
            revision: 1,
            category: HealthCategory::Storage,
            confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::Moderate,
            i18n_key: "clickhouse.health.rules.too_many_parts".to_string(),
            applicable_engines: vec!["ClickHouse".to_string()],
            required_privileges: vec!["SELECT ON system.parts".to_string()],
            target: target.to_string(),
            severity,
            measured: "280 active parts".to_string(),
            threshold: ">= 250 critical".to_string(),
            evidence: Some(EvidenceTable {
                columns: vec![
                    "database".to_string(),
                    "table".to_string(),
                    "active_parts".to_string(),
                ],
                rows: vec![vec![
                    "analytics".to_string(),
                    "events".to_string(),
                    "280".to_string(),
                ]],
            }),
            sql:
                "SELECT count() FROM system.parts WHERE database = 'analytics' AND table = 'events'"
                    .to_string(),
            remediation: "Batch inserts to at least 10,000 rows per write.".to_string(),
            docs: "https://clickhouse.com/docs/operations/system-tables/parts".to_string(),
        }
    }

    fn sample_report(findings: Vec<HealthFinding>) -> HealthReport {
        HealthReport {
            window: ScanWindow {
                workload_hours: 24,
                rows_per_collector: 200,
            },
            checks: vec![
                RuleResult {
                    rule_id: "too_many_parts".to_string(),
                    title: "Too many active parts".to_string(),
                    category: HealthCategory::Storage,
                    revision: 1,
                    i18n_key: String::new(),
                    status: if findings.is_empty() {
                        CheckStatus::Ok
                    } else {
                        CheckStatus::Critical
                    },
                    severity: if findings.is_empty() {
                        Severity::Healthy
                    } else {
                        Severity::Critical
                    },
                    summary: "Inspected 1 MergeTree partition.".to_string(),
                    reason: None,
                    findings: findings.clone(),
                },
                RuleResult {
                    rule_id: "expensive_queries".to_string(),
                    title: "Expensive queries".to_string(),
                    category: HealthCategory::Workload,
                    revision: 1,
                    i18n_key: String::new(),
                    status: CheckStatus::PermissionDenied,
                    severity: Severity::Unknown,
                    summary: String::new(),
                    reason: Some("ACCESS_DENIED reading system.query_log".to_string()),
                    findings: Vec::new(),
                },
            ],
            findings,
        }
    }

    #[test]
    fn severity_and_status_localization_mappings_cover_all_variants() {
        assert_eq!(severity_label(Severity::Healthy), "Healthy");
        assert_eq!(severity_label(Severity::Warning), "Warning");
        assert_eq!(severity_label(Severity::Critical), "Critical");
        assert_eq!(severity_label(Severity::Unknown), "Unknown");

        assert_eq!(check_status_label(CheckStatus::Ok), "Healthy");
        assert_eq!(
            check_status_label(CheckStatus::PermissionDenied),
            "PERMISSION DENIED"
        );
        assert_eq!(check_status_label(CheckStatus::Unsupported), "UNSUPPORTED");
        assert_eq!(check_status_label(CheckStatus::Skipped), "SKIPPED");
    }

    #[test]
    fn findings_checks_and_evidence_grid_sets_build_expected_rows() {
        let finding = sample_finding("too_many_parts", "`analytics`.`events`", Severity::Critical);
        let report = sample_report(vec![finding.clone()]);

        let findings_set = build_findings_query_set(&report.findings);
        assert_eq!(findings_set.columns.len(), 7);
        assert_eq!(findings_set.rows.len(), 1);
        assert_eq!(
            findings_set.rows[0][0],
            CellValue::String("Critical".to_string())
        );
        assert_eq!(
            findings_set.rows[0][1],
            CellValue::String("too_many_parts".to_string())
        );
        assert_eq!(
            findings_set.rows[0][6],
            CellValue::String("Moderate".to_string())
        );

        let checks_set = build_checks_query_set(&report.checks);
        assert_eq!(checks_set.columns.len(), 3);
        assert_eq!(checks_set.rows.len(), 2);
        assert_eq!(
            checks_set.rows[1][1],
            CellValue::String("PERMISSION DENIED".to_string())
        );
        assert_eq!(
            checks_set.rows[1][2],
            CellValue::String("ACCESS_DENIED reading system.query_log".to_string())
        );

        let ev_set = build_evidence_query_set(finding.evidence.as_ref().unwrap());
        assert_eq!(ev_set.columns.len(), 3);
        assert_eq!(ev_set.rows.len(), 1);
        assert_eq!(
            ev_set.rows[0][0],
            CellValue::String("analytics".to_string())
        );
    }

    #[test]
    fn report_diff_and_envelope_exports_honor_redaction() {
        let prev = sample_report(vec![
            sample_finding("too_many_parts", "`analytics`.`events`", Severity::Critical),
            sample_finding("stuck_mutations", "`analytics`.`old`", Severity::Warning),
        ]);
        let curr = sample_report(vec![
            sample_finding("too_many_parts", "`analytics`.`events`", Severity::Warning),
            sample_finding("low_disk_space", "default", Severity::Critical),
        ]);
        let diff = compare_reports(&prev, &curr);
        let banner = format_diff_banner(&diff);
        assert!(banner.contains("1 resolved"), "{banner}");
        assert!(banner.contains("1 new"), "{banner}");
        assert!(banner.contains("0 worsened"), "{banner}");
        assert!(banner.contains("1 improved"), "{banner}");

        let redacted_md = format_report_export(
            &prev,
            ReportExportFormat::Markdown,
            true,
            Some("24.8.1"),
            Some("prod-ch"),
            "analytics",
            "cluster_a",
        );
        assert!(!redacted_md.contains("'analytics'"), "{redacted_md}");
        assert!(redacted_md.contains("<redacted>"), "{redacted_md}");

        let raw_json = format_report_export(
            &prev,
            ReportExportFormat::Json,
            false,
            Some("24.8.1"),
            Some("prod-ch"),
            "analytics",
            "cluster_a",
        );
        assert!(raw_json.contains("\"analytics\""), "{raw_json}");
        assert!(raw_json.contains("\"24.8.1\""), "{raw_json}");

        let html = format_report_export(
            &prev,
            ReportExportFormat::Html,
            true,
            Some("24.8.1"),
            None,
            "",
            "",
        );
        assert!(html.contains("<!DOCTYPE html>"), "{html}");
        assert!(!html.contains("'analytics'"), "{html}");
    }
}
