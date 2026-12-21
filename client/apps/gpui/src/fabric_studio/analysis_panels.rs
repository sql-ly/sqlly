//! Interactive analysis & action panels embedded across Fabric Studio:
//! 1. Pipeline DAG & critical path summary + Copy Mermaid DAG (`runs_ui.rs`, `definition_ui.rs`)
//! 2. Semantic Model TMDL & Local BPA findings with jump-to-part/line (`definition_ui.rs`)
//! 3. Delta Maintenance & Storage Cost summary + Copy Spark notebook + Query `Files/` with DuckDB (`table_health.rs`)
//! 4. Effective Access Simulator quick-filter (`access.rs`)

use std::collections::BTreeMap;

use gpui::{Context, Div, FontWeight, ParentElement, Styled, div, prelude::*, px};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_fabric::ResourceKey;
use sqlly_fabric::access::AccessReport;
use sqlly_fabric::bpa::{BpaReport, BpaSeverity, run_bpa};
use sqlly_fabric::definition::DecodedDefinition;
use sqlly_fabric::duckdb_onelake::{
    DuckDbQuerySpec, OneLakeFileFormat, OneLakeTarget, generate_duckdb_query,
};
use sqlly_fabric::effective_access::{
    EffectiveAccessInput, EffectiveAccessMatrix, simulate_effective_access,
};
use sqlly_fabric::maintenance_planner::{
    DEFAULT_RETENTION_HOURS, MaintenancePlan, MaintenancePriority, build_maintenance_plan,
    from_table_health,
};
use sqlly_fabric::pipeline_dag::{
    PipelineDag, parse_pipeline_dag_from_definition, pipeline_dag_to_mermaid,
};
use sqlly_fabric::storage_breakdown::{
    DEFAULT_ONELAKE_PRICE_PER_GB_MONTH, LakehouseStorageInput, TableStorageInput,
    TenantStorageBreakdown, analyze_storage_breakdown,
};
use sqlly_fabric::table_health::LakehouseHealth;
use sqlly_fabric::tmdl_explorer::{SemanticModelGraph, parse_semantic_model};

use super::*;

const MAX_EFFECTIVE_ACCESS_ROWS: usize = 8;
const MAX_BPA_FINDINGS_SHOWN: usize = 24;

/// Pure summary of Delta maintenance & OneLake storage cost for one lakehouse.
pub(super) struct HealthAnalysisSummary {
    pub plan: MaintenancePlan,
    pub storage: TenantStorageBreakdown,
    pub priority_table_count: usize,
}

/// Computes the maintenance plan and storage cost breakdown for a loaded
/// [`LakehouseHealth`] report.
pub(super) fn summarize_lakehouse_health(
    workspace_name: &str,
    lakehouse_name: &str,
    health: &LakehouseHealth,
) -> HealthAnalysisSummary {
    let maint_inputs: Vec<_> = health
        .tables
        .iter()
        .filter(|th| th.log.is_ok())
        .map(|th| from_table_health(workspace_name, lakehouse_name, th, 0))
        .collect();
    let plan = build_maintenance_plan(&maint_inputs, DEFAULT_RETENTION_HOURS);
    let priority_table_count = plan
        .candidates
        .iter()
        .filter(|c| {
            matches!(
                c.priority_tier,
                MaintenancePriority::High | MaintenancePriority::Medium
            )
        })
        .count();

    let table_storage: Vec<TableStorageInput> = health
        .tables
        .iter()
        .filter_map(|th| {
            let files = th.files()?;
            Some(TableStorageInput {
                table_name: th.table.display(),
                active_bytes: files.total_bytes,
                time_travel_bytes: 0,
                orphan_bytes: 0,
            })
        })
        .collect();
    let lh_input = LakehouseStorageInput {
        workspace_id: health.lakehouse.workspace_id.clone(),
        workspace_name: workspace_name.to_string(),
        lakehouse_id: health.lakehouse.item_id.clone(),
        lakehouse_name: lakehouse_name.to_string(),
        files_bytes: 0,
        tables: table_storage,
    };
    let storage = analyze_storage_breakdown(&[lh_input], DEFAULT_ONELAKE_PRICE_PER_GB_MONTH);

    HealthAnalysisSummary {
        plan,
        storage,
        priority_table_count,
    }
}

/// Builds a local zero-CU DuckDB query over a lakehouse's `Files/` folder.
pub(super) fn duckdb_query_for_files_folder(
    lakehouse: &ResourceKey,
) -> Result<DuckDbQuerySpec, String> {
    let target = OneLakeTarget::FilesFolder {
        workspace_id: lakehouse.workspace_id.clone(),
        lakehouse_id: lakehouse.item_id.clone(),
        relative_path: "*.parquet".to_string(),
        format: OneLakeFileFormat::Parquet,
    };
    generate_duckdb_query(&target, Some(100), true)
}

/// Parses a Semantic Model definition into its TMDL graph + local BPA report
/// when the definition contains TMDL parts or semantic model objects.
pub(super) fn analyze_semantic_model_definition(
    def: &DecodedDefinition,
) -> Option<(SemanticModelGraph, BpaReport)> {
    let has_tmdl = def
        .parts
        .iter()
        .any(|p| p.kind == PartKind::Tmdl || p.path.to_ascii_lowercase().ends_with(".tmdl"));
    if !has_tmdl {
        return None;
    }
    let model = parse_semantic_model(def);
    let bpa = run_bpa(&model);
    Some((model, bpa))
}

/// Simulates effective access across Workspace Roles and OneLake Data Access
/// Roles for the loaded [`AccessReport`], filtered by `principal_filter`.
pub(super) fn simulate_report_effective_access(
    report: &AccessReport,
    principal_filter: &str,
) -> EffectiveAccessMatrix {
    let input = EffectiveAccessInput::from_access_report(report, BTreeMap::new(), Vec::new());
    let needle = principal_filter.trim();
    simulate_effective_access(&input, (!needle.is_empty()).then_some(needle))
}

fn panel_card() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(s(6.0))
        .p(s(12.0))
        .rounded(s(6.0))
        .border_1()
        .border_color(Theme::border())
        .bg(Theme::row_hover())
}

impl FabricStudioView {
    /// 1. Pipeline DAG & Bottleneck summary card (used in `runs_ui.rs` and
    ///    `definition_ui.rs` when viewing a Data Pipeline).
    pub(super) fn render_pipeline_dag_panel(
        &self,
        pipeline_name: &str,
        def: &DecodedDefinition,
        id_prefix: &'static str,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let dag: PipelineDag = parse_pipeline_dag_from_definition(pipeline_name, def).ok()?;
        let mermaid = pipeline_dag_to_mermaid(&dag);
        let stats = tf(
            "fabric_studio.analysis.pipeline_dag_stats",
            &[
                ("activities", dag.nodes.len().to_string().as_str()),
                ("waves", dag.waves.len().to_string().as_str()),
                ("edges", dag.edges.len().to_string().as_str()),
            ],
        );
        let critical = if dag.critical_path.is_empty() {
            None
        } else {
            Some(tf(
                "fabric_studio.analysis.pipeline_dag_critical_path",
                &[("path", dag.critical_path.join(" -> ").as_str())],
            ))
        };
        let cycle_warn = dag.has_cycle.then(|| {
            tf(
                "fabric_studio.analysis.pipeline_dag_cycle_warning",
                &[("nodes", dag.cycle_nodes.join(", ").as_str())],
            )
        });

        Some(
            panel_card()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(s(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(s(2.0))
                                .min_w_0()
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Theme::text())
                                        .child(t("fabric_studio.analysis.pipeline_dag_title")),
                                )
                                .child(div().text_color(Theme::text_dim()).child(stats)),
                        )
                        .child(
                            Button::new(id_prefix)
                                .small()
                                .outline()
                                .icon(Icon::empty().path(AppIcon::Copy.path()))
                                .label(t("fabric_studio.analysis.pipeline_dag_copy_mermaid"))
                                .tooltip(t(
                                    "fabric_studio.analysis.pipeline_dag_copy_mermaid_tooltip",
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy(mermaid.clone(), "fabric_studio.notices.copied", cx)
                                })),
                        ),
                )
                .when_some(critical, |d, line| {
                    d.child(
                        div()
                            .font_family(mono())
                            .text_size(px(Theme::font_size_ratio(0.9)))
                            .text_color(Theme::text())
                            .whitespace_normal()
                            .child(line),
                    )
                })
                .when_some(cycle_warn, |d, warn| {
                    d.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(s(6.0))
                            .text_color(Theme::error())
                            .child(glyph(IconName::TriangleAlert, Theme::error()))
                            .child(warn),
                    )
                }),
        )
    }

    /// 2. Semantic Model TMDL & Local BPA findings panel with jump-to-part/line
    ///    actions (used in `definition_ui.rs`).
    pub(super) fn render_tmdl_bpa_panel(
        &self,
        def: &DecodedDefinition,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let (_model, bpa) = analyze_semantic_model_definition(def)?;
        let model_stats = tf(
            "fabric_studio.analysis.bpa_model_stats",
            &[
                ("tables", bpa.tables_checked.to_string().as_str()),
                ("measures", bpa.measures_checked.to_string().as_str()),
                (
                    "relationships",
                    bpa.relationships_checked.to_string().as_str(),
                ),
            ],
        );
        let counts = tf(
            "fabric_studio.analysis.bpa_counts",
            &[
                ("errors", bpa.error_count.to_string().as_str()),
                ("warnings", bpa.warning_count.to_string().as_str()),
                ("infos", bpa.info_count.to_string().as_str()),
            ],
        );

        let mut card = panel_card().child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(s(8.0))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::text())
                        .child(t("fabric_studio.analysis.bpa_title")),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(s(10.0))
                        .text_size(px(Theme::font_size_ratio(0.9)))
                        .text_color(Theme::text_dim())
                        .child(model_stats)
                        .child(counts),
                ),
        );

        if bpa.findings.is_empty() {
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .text_color(Theme::text_dim())
                    .child(glyph(IconName::CircleCheck, Theme::success()))
                    .child(t("fabric_studio.analysis.bpa_clean")),
            );
            return Some(card);
        }

        let mut list = div()
            .id("fabric-bpa-findings-list")
            .flex()
            .flex_col()
            .gap(s(4.0))
            .max_h(s(180.0))
            .overflow_y_scroll();

        for (ix, finding) in bpa.findings.iter().take(MAX_BPA_FINDINGS_SHOWN).enumerate() {
            let (sev_label, sev_color) = match finding.severity {
                BpaSeverity::Error => (
                    t("fabric_studio.analysis.bpa_severity_error"),
                    Theme::error(),
                ),
                BpaSeverity::Warning => (
                    t("fabric_studio.analysis.bpa_severity_warning"),
                    Theme::warning(),
                ),
                BpaSeverity::Info => (
                    t("fabric_studio.analysis.bpa_severity_info"),
                    Theme::text_dim(),
                ),
            };
            let source_path = finding.source_path.clone();
            let line_num = finding.line.max(1);
            let jump_label = format!("{}:{}", source_path, line_num);
            let jump_tip = tf(
                "fabric_studio.analysis.bpa_jump_tooltip",
                &[
                    ("path", source_path.as_str()),
                    ("line", line_num.to_string().as_str()),
                ],
            );

            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .px(s(6.0))
                            .py(s(1.0))
                            .rounded(s(4.0))
                            .border_1()
                            .border_color(sev_color)
                            .text_size(px(Theme::font_size_ratio(0.82)))
                            .text_color(sev_color)
                            .child(format!("{} · {}", finding.rule_id, sev_label)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(Theme::text())
                            .child(format!("{}: {}", finding.rule_name, finding.message)),
                    )
                    .child(
                        Button::new(("fabric-bpa-jump", ix))
                            .xsmall()
                            .ghost()
                            .label(jump_label)
                            .tooltip(jump_tip)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.jump_to_definition_line(
                                    source_path.clone(),
                                    line_num,
                                    window,
                                    cx,
                                );
                            })),
                    ),
            );
        }

        Some(card.child(list))
    }

    /// 3. Delta Maintenance & Storage Cost summary card + Copy Spark notebook +
    ///    Query `Files/` with DuckDB (0 CU) quick action (used in `table_health.rs`).
    pub(super) fn render_maintenance_storage_panel(
        &self,
        h: &LakehouseHealth,
        cx: &mut Context<Self>,
    ) -> Div {
        let workspace_name = self
            .state
            .inventory
            .ready()
            .and_then(|inv| {
                inv.workspaces
                    .iter()
                    .find(|w| w.id == h.lakehouse.workspace_id)
                    .map(|w| w.display_name.as_str())
            })
            .unwrap_or(&h.lakehouse.workspace_id);
        let lakehouse_name = self.item_name(&h.lakehouse);
        let summary = summarize_lakehouse_health(workspace_name, &lakehouse_name, h);

        let stats = tf(
            "fabric_studio.analysis.maintenance_stats",
            &[
                (
                    "reclaimable_gb",
                    format!("{:.2}", summary.plan.total_estimated_gb_saved).as_str(),
                ),
                (
                    "priority_count",
                    summary.priority_table_count.to_string().as_str(),
                ),
                (
                    "monthly_cost",
                    format!("{:.2}", summary.storage.estimated_monthly_cost_usd).as_str(),
                ),
            ],
        );

        let ipynb = summary.plan.spark_notebook_ipynb;
        let files_spec = duckdb_query_for_files_folder(&h.lakehouse).ok();
        let files_title = tf(
            "fabric_studio.analysis.maintenance_files_tab_title",
            &[("lakehouse", lakehouse_name.as_str())],
        );

        panel_card()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(s(2.0))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::text())
                            .child(t("fabric_studio.analysis.maintenance_title")),
                    )
                    .child(div().text_color(Theme::text_dim()).child(stats)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(s(8.0))
                    .child(
                        Button::new("fabric-health-copy-spark-notebook")
                            .small()
                            .outline()
                            .icon(Icon::empty().path(AppIcon::Copy.path()))
                            .label(t("fabric_studio.analysis.maintenance_copy_notebook"))
                            .tooltip(t(
                                "fabric_studio.analysis.maintenance_copy_notebook_tooltip",
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy(ipynb.clone(), "fabric_studio.notices.copied", cx)
                            })),
                    )
                    .when_some(files_spec, |d, spec| {
                        let sql = spec.sql;
                        let title = files_title.clone();
                        d.child(
                            Button::new("fabric-health-duckdb-files")
                                .small()
                                .outline()
                                .label(t("fabric_studio.analysis.maintenance_query_files_duckdb"))
                                .tooltip(t(
                                    "fabric_studio.analysis.maintenance_query_files_duckdb_tooltip",
                                ))
                                .on_click(cx.listener(move |_this, _, _, cx| {
                                    cx.emit(FabricStudioEvent::OpenDuckDbQuery {
                                        title: title.clone(),
                                        sql: sql.clone(),
                                    });
                                })),
                        )
                    }),
            )
    }

    /// 4. Effective Access Simulator quick-filter summary (used in `access.rs`).
    pub(super) fn render_effective_access_panel(&self, report: &AccessReport) -> Div {
        let matrix = simulate_report_effective_access(report, &self.state.access.principal_filter);
        let summary_line = tf(
            "fabric_studio.analysis.effective_access_summary",
            &[
                ("matched", matrix.principals.len().to_string().as_str()),
                ("bypasses", matrix.total_bypass_notes.to_string().as_str()),
            ],
        );

        let mut card = panel_card().child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(s(8.0))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::text())
                        .child(t("fabric_studio.analysis.effective_access_title")),
                )
                .child(div().text_color(Theme::text_dim()).child(summary_line)),
        );

        if matrix.principals.is_empty() {
            return div().px(s(16.0)).pt(s(10.0)).child(
                card.child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(t("fabric_studio.analysis.effective_access_empty")),
                ),
            );
        }

        let mut rows = div().flex().flex_col().gap(s(4.0));
        for entry in matrix.principals.iter().take(MAX_EFFECTIVE_ACCESS_ROWS) {
            let label = entry
                .principal
                .display_name
                .clone()
                .unwrap_or_else(|| entry.principal.id.clone());
            let row_stats = tf(
                "fabric_studio.analysis.effective_access_row_stats",
                &[
                    (
                        "workspaces",
                        entry.workspace_access.len().to_string().as_str(),
                    ),
                    ("onelake", entry.onelake_access.len().to_string().as_str()),
                ],
            );
            let bypass_count = entry.bypass_notes.len();
            rows = rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(s(8.0))
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(Theme::text())
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(Theme::font_size_ratio(0.88)))
                            .text_color(Theme::text_dim())
                            .child(row_stats),
                    )
                    .when(bypass_count > 0, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .px(s(6.0))
                                .py(s(1.0))
                                .rounded(s(4.0))
                                .border_1()
                                .border_color(Theme::warning())
                                .text_size(px(Theme::font_size_ratio(0.82)))
                                .text_color(Theme::warning())
                                .child(tf(
                                    "fabric_studio.analysis.effective_access_bypass_badge",
                                    &[("count", bypass_count.to_string().as_str())],
                                )),
                        )
                    }),
            );
        }

        card = card.child(rows);
        if matrix.principals.len() > MAX_EFFECTIVE_ACCESS_ROWS {
            card = card.child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.86)))
                    .text_color(Theme::text_dim())
                    .child(tf(
                        "fabric_studio.analysis.effective_access_more",
                        &[
                            ("shown", MAX_EFFECTIVE_ACCESS_ROWS.to_string().as_str()),
                            ("total", matrix.principals.len().to_string().as_str()),
                        ],
                    )),
            );
        }

        div().px(s(16.0)).pt(s(10.0)).child(card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_fabric::definition::{DecodedPart, PartKind};

    #[test]
    fn semantic_model_tmdl_definition_runs_bpa() {
        let tmdl = "model Model\n\tannotation __PBI_TimeIntelligenceEnabled = 1\n";
        let def = DecodedDefinition {
            format: Some("TMDL".into()),
            parts: vec![DecodedPart {
                path: "definition/model.tmdl".into(),
                kind: PartKind::Tmdl,
                bytes: tmdl.as_bytes().to_vec(),
                text: Some(tmdl.into()),
                sha256: "abc".into(),
            }],
            rejected: Vec::new(),
        };
        let (_, bpa) = analyze_semantic_model_definition(&def).expect("TMDL parts analyzed");
        assert!(
            bpa.findings.iter().any(|f| f.rule_id == "BPA001"),
            "expected BPA001 for __PBI_TimeIntelligenceEnabled = 1"
        );
    }

    #[test]
    fn files_folder_duckdb_query_targets_onelake_files() {
        let key = ResourceKey {
            workspace_id: "11111111-1111-1111-1111-111111111111".into(),
            item_id: "22222222-2222-2222-2222-222222222222".into(),
        };
        let spec = duckdb_query_for_files_folder(&key).expect("valid Files/ DuckDB spec");
        assert!(spec.abfss_uri.contains("/Files/"));
        assert!(spec.sql.contains("read_parquet"));
    }

    #[test]
    fn sample_access_report_simulates_effective_access_with_filter() {
        let report = sqlly_fabric::sample_access::sample_access(Utc::now(), true);
        let all = simulate_report_effective_access(&report, "");
        assert!(!all.principals.is_empty());
        let first_name = all.principals[0]
            .principal
            .display_name
            .as_deref()
            .unwrap_or(&all.principals[0].principal.id);
        let filtered = simulate_report_effective_access(&report, first_name);
        assert!(!filtered.principals.is_empty());
        assert!(filtered.principals.len() <= all.principals.len());
    }
}
