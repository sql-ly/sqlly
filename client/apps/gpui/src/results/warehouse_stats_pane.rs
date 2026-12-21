//! The Stats tab shown for Snowflake, BigQuery, Databricks and Redshift
//! results. The figures come from [`super::warehouse_stats`].

use std::collections::HashMap;

use gpui::ClipboardItem;
use gpui_component::button::Button;

use super::clickhouse_telemetry::format_compact_bytes;
use super::warehouse_stats::{Fact, FactValue, MAX_STATEMENTS, WarehouseRun, facts_for};
use super::*;
use crate::number_format::group_digits;

/// Width of the label column.
const LABEL_WIDTH: f32 = 160.0;

/// Summary of an on-demand Snowflake `GET_QUERY_OPERATOR_STATS` profile.
#[derive(Debug, Clone, Default)]
pub(crate) struct SnowflakeProfileSummary {
    pub(crate) operator_count: usize,
    pub(crate) partitions_scanned: Option<u64>,
    pub(crate) partitions_total: Option<u64>,
    pub(crate) bytes_scanned: Option<u64>,
    pub(crate) bytes_spilled_local: Option<u64>,
    pub(crate) bytes_spilled_remote: Option<u64>,
    pub(crate) cache_hit_pct: Option<f64>,
}

#[derive(Default)]
pub(crate) struct WarehouseStatsTab {
    pub(super) active: bool,
    pub(super) run: WarehouseRun,
    pub(super) cents_per_tib: Option<u32>,
    pub(super) copied_query_id: Option<String>,
    pub(super) snowflake_profile_loading: Option<String>,
    pub(super) snowflake_profiles: HashMap<String, SnowflakeProfileSummary>,
}

impl ResultsView {
    pub(crate) fn set_bigquery_cents_per_tib(&mut self, cents_per_tib: Option<u32>) {
        self.warehouse_stats.cents_per_tib = cents_per_tib;
    }

    pub(crate) fn has_warehouse_results(&self) -> bool {
        self.source_db_type
            .is_some_and(crate::engine_form::is_warehouse)
    }

    pub(super) fn record_warehouse_statistics(
        &mut self,
        statistics: &sqlly_core::ServerStatistics,
        cx: &mut Context<Self>,
    ) {
        if self.has_warehouse_results() {
            self.warehouse_stats.run.record(statistics.clone());
            self.maybe_load_bigquery_stage_plan(statistics, cx);
        }
    }

    /// Auto-load BigQuery's stage DAG into the Execution Plan view whenever
    /// completed job statistics carry a `queryPlan` array, without stealing
    /// focus from the active Results tab.
    fn maybe_load_bigquery_stage_plan(
        &mut self,
        statistics: &sqlly_core::ServerStatistics,
        cx: &mut Context<Self>,
    ) {
        if self.source_db_type != Some(sqlly_lang::sqlmodel::DatabaseType::BigQuery) {
            return;
        }
        if statistics.raw_json.trim().is_empty() || !statistics.raw_json.contains("queryPlan") {
            return;
        }
        let Ok(plan) = sqlly_intel::plans::parse_bigquery_query_plan(&statistics.raw_json) else {
            return;
        };
        let query_context = String::new();
        let view = self.execution_plan_view(cx);
        view.update(cx, |view, cx| {
            view.set_plans_with_schema(PlanKind::Actual, query_context, vec![plan], None, cx);
        });
    }

    pub(crate) fn set_snowflake_profile_loading(
        &mut self,
        query_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.warehouse_stats.snowflake_profile_loading = query_id;
        cx.notify();
    }

    pub(crate) fn apply_snowflake_query_profile(
        &mut self,
        query_id: String,
        summary: SnowflakeProfileSummary,
        plan: Option<sqlly_services::plans::ExecutionPlan>,
        cx: &mut Context<Self>,
    ) {
        if self.warehouse_stats.snowflake_profile_loading.as_deref() == Some(query_id.as_str()) {
            self.warehouse_stats.snowflake_profile_loading = None;
        }
        self.warehouse_stats
            .snowflake_profiles
            .insert(query_id, summary);
        if let Some(plan) = plan {
            let query_context = String::new();
            let view = self.execution_plan_view(cx);
            view.update(cx, |view, cx| {
                view.set_plans_with_schema(PlanKind::Actual, query_context, vec![plan], None, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn render_warehouse_stats_tab(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let is_active = self.active_output_tab() == OutputPanelTab::WarehouseStats;
        self.tab_button(
            "warehouse-stats-tab",
            OutputPanelTab::WarehouseStats.label(),
            is_active,
            OutputPanelTab::WarehouseStats.tooltip(),
            |this, cx| this.select_output_tab(OutputPanelTab::WarehouseStats, cx),
            cx,
        )
    }

    pub(super) fn render_warehouse_stats_pane(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let pane = div()
            .id("warehouse-stats-pane")
            .size_full()
            .overflow_y_scroll()
            .px(px(s(12.0)))
            .py(px(s(8.0)))
            .flex()
            .flex_col()
            .gap(px(s(12.0)))
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text());
        let note = |text: String| div().text_color(Theme::text_dim()).child(text);
        let run = &self.warehouse_stats.run;
        if run.statements().is_empty() {
            return pane
                .child(note(crate::localization::text(if self.is_running {
                    "warehouse.stats.running"
                } else {
                    "warehouse.stats.nothing_reported"
                })))
                .into_any_element();
        }
        let is_snowflake =
            self.source_db_type == Some(sqlly_lang::sqlmodel::DatabaseType::Snowflake);
        let several = run.statements().len() > 1 || run.dropped() > 0;
        let blocks =
            run.statements().iter().enumerate().map(|(index, stats)| {
                let query_id = stats
                    .request_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(ToOwned::to_owned);
                let loaded_profile = query_id
                    .as_deref()
                    .and_then(|id| self.warehouse_stats.snowflake_profiles.get(id))
                    .cloned();
                let is_loading_profile = query_id.as_deref().is_some_and(|id| {
                    self.warehouse_stats.snowflake_profile_loading.as_deref() == Some(id)
                });

                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(4.0)))
                    .children(several.then(|| {
                        note(crate::localization::format(
                            "warehouse.stats.statement_number",
                            &[("number", &(run.dropped() + index + 1).to_string())],
                        ))
                    }))
                    .children(
                        facts_for(
                            self.source_db_type,
                            stats,
                            self.warehouse_stats.cents_per_tib,
                        )
                        .into_iter()
                        .map(|(fact, value)| {
                            let missing = value == FactValue::NotReported;
                            let copy_button = if fact == Fact::QueryId {
                                query_id.clone().map(|qid| {
                                    let copied = self.warehouse_stats.copied_query_id.as_deref()
                                        == Some(qid.as_str());
                                    let label = crate::localization::text(if copied {
                                        "warehouse.stats.query_id_copied_button"
                                    } else {
                                        "warehouse.stats.copy_query_id"
                                    });
                                    let qid_for_click = qid.clone();
                                    Button::new(SharedString::from(format!(
                                        "warehouse-copy-query-id-{index}"
                                    )))
                                    .outline()
                                    .xsmall()
                                    .label(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            qid_for_click.clone(),
                                        ));
                                        this.warehouse_stats.copied_query_id =
                                            Some(qid_for_click.clone());
                                        cx.emit(ResultsViewEvent::WarehouseQueryIdCopied {
                                            query_id: qid_for_click.clone(),
                                        });
                                        cx.notify();
                                    }))
                                })
                            } else {
                                None
                            };
                            let profile_button = if fact == Fact::QueryId && is_snowflake {
                                query_id.clone().map(|qid| {
                                    let label = crate::localization::text(if is_loading_profile {
                                        "warehouse.stats.loading_query_profile"
                                    } else {
                                        "warehouse.stats.load_query_profile"
                                    });
                                    let qid_for_click = qid.clone();
                                    Button::new(SharedString::from(format!(
                                        "warehouse-load-profile-{index}"
                                    )))
                                    .outline()
                                    .xsmall()
                                    .disabled(is_loading_profile)
                                    .label(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.warehouse_stats.snowflake_profile_loading =
                                            Some(qid_for_click.clone());
                                        cx.emit(ResultsViewEvent::SnowflakeQueryProfileRequested {
                                            query_id: qid_for_click.clone(),
                                        });
                                        cx.notify();
                                    }))
                                })
                            } else {
                                None
                            };

                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(s(8.0)))
                                .child(
                                    div()
                                        .w(px(s(LABEL_WIDTH)))
                                        .flex_shrink_0()
                                        .text_color(Theme::text_dim())
                                        .child(fact.label()),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .when(missing, |d| d.text_color(Theme::text_dim()))
                                        .child(value.text()),
                                )
                                .children(copy_button)
                                .children(profile_button)
                        }),
                    )
                    .children(loaded_profile.map(|profile| {
                        let mut parts = vec![crate::localization::format(
                            "warehouse.stats.profile_operators",
                            &[("count", &group_digits(profile.operator_count as u64))],
                        )];
                        if let Some(scanned) = profile.partitions_scanned {
                            let part_text = match profile.partitions_total {
                                Some(total) => crate::localization::format(
                                    "warehouse.stats.partitions_value",
                                    &[
                                        ("scanned", &group_digits(scanned)),
                                        ("total", &group_digits(total)),
                                    ],
                                ),
                                None => group_digits(scanned),
                            };
                            parts.push(crate::localization::format(
                                "warehouse.stats.profile_pruning",
                                &[("partitions", &part_text)],
                            ));
                        }
                        if let Some(bytes) = profile.bytes_scanned {
                            parts.push(crate::localization::format(
                                "warehouse.stats.profile_scanned",
                                &[("bytes", &format_compact_bytes(bytes))],
                            ));
                        }
                        if let Some(local) = profile.bytes_spilled_local.filter(|v| *v > 0) {
                            parts.push(crate::localization::format(
                                "warehouse.stats.profile_spill_local",
                                &[("bytes", &format_compact_bytes(local))],
                            ));
                        }
                        if let Some(remote) = profile.bytes_spilled_remote.filter(|v| *v > 0) {
                            parts.push(crate::localization::format(
                                "warehouse.stats.profile_spill_remote",
                                &[("bytes", &format_compact_bytes(remote))],
                            ));
                        }
                        if let Some(pct) = profile.cache_hit_pct {
                            parts.push(crate::localization::format(
                                "warehouse.stats.profile_cache",
                                &[("percent", &format!("{pct:.0}%"))],
                            ));
                        }
                        div()
                            .mt(px(s(4.0)))
                            .px(px(s(8.0)))
                            .py(px(s(6.0)))
                            .rounded(px(s(4.0)))
                            .bg(Theme::panel_bg())
                            .border_1()
                            .border_color(Theme::border())
                            .flex()
                            .flex_col()
                            .gap(px(s(2.0)))
                            .child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.9)))
                                    .text_color(Theme::text_dim())
                                    .child(crate::localization::text(
                                        "warehouse.stats.profile_summary_title",
                                    )),
                            )
                            .child(div().whitespace_normal().child(parts.join(" · ")))
                    }))
            });
        pane.children((run.dropped() > 0).then(|| {
            note(crate::localization::format(
                "warehouse.stats.older_left_out",
                &[("count", &MAX_STATEMENTS.to_string())],
            ))
        }))
        .children(blocks)
        .into_any_element()
    }
}
