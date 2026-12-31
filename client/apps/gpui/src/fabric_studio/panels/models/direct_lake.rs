//! Direct Lake limits of the selected model, and what the model itself says
//! about falling back.

use sqlly_fabric::direct_lake::{
    DirectLakeBehavior, DirectLakeFinding, DirectLakeMode, DirectLakeModelCheck, DirectLakeReport,
    FallbackRisk, GUARDRAILS_CHECKED_ON, GUARDRAILS_SOURCE_URL, direct_lake_to_markdown,
};
use sqlly_fabric::models::traits::{TABLE_TRAITS_QUERY, TableTrait};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::plane::Plane;
use sqlly_fabric::table_health::megabytes;

use super::*;

pub(super) struct TraitsView {
    pub tables: Vec<TableTrait>,
    pub read_at: DateTime<Utc>,
}

/// The table grid's content, which is also what it is rebuilt on.
pub(super) type TableRows = (
    Vec<(String, String, Option<u64>, Option<u64>, String, String)>,
    u64,
);

fn risk_text(risk: FallbackRisk) -> String {
    t(match risk {
        FallbackRisk::Low => "fabric_studio.models.risk_low",
        FallbackRisk::NotChecked => "fabric_studio.models.risk_not_checked",
        FallbackRisk::Elevated => "fabric_studio.models.risk_elevated",
        FallbackRisk::High => "fabric_studio.models.risk_high",
        FallbackRisk::OverLimit => "fabric_studio.models.risk_over",
    })
}

fn finding_text(finding: DirectLakeFinding) -> String {
    t(match finding {
        DirectLakeFinding::UnknownCapacity => "fabric_studio.models.found_unknown_capacity",
        DirectLakeFinding::HealthNotLoaded => "fabric_studio.models.found_no_health",
        DirectLakeFinding::SeveralTables => "fabric_studio.models.found_several",
        DirectLakeFinding::OverFileLimit => "fabric_studio.models.found_over_files",
        DirectLakeFinding::NearFileLimit => "fabric_studio.models.found_near_files",
        DirectLakeFinding::DeletionVectors => "fabric_studio.models.found_deletion_vectors",
        DirectLakeFinding::VOrderOff => "fabric_studio.models.found_v_order",
        DirectLakeFinding::SmallFiles => "fabric_studio.models.found_small_files",
    })
}

fn effect_text(check: &DirectLakeModelCheck) -> String {
    t(match (check.mode, check.behavior) {
        (DirectLakeMode::OneLake, _) => "fabric_studio.models.effect_onelake",
        (DirectLakeMode::Sql, DirectLakeBehavior::Automatic) => "fabric_studio.models.effect_sql",
        (DirectLakeMode::Sql, DirectLakeBehavior::DirectLakeOnly) => {
            "fabric_studio.models.effect_sql_only"
        }
        (DirectLakeMode::Sql, DirectLakeBehavior::DirectQueryOnly) => {
            "fabric_studio.models.effect_direct_query"
        }
        (DirectLakeMode::Unknown, _) => "fabric_studio.models.effect_unknown",
    })
}

fn table_grid(rows: &TableRows, cx: &mut App) -> Option<Grid> {
    let columns = vec![
        text_column("fabric_studio.health.col_table"),
        text_column("fabric_studio.models.col_source_table"),
        text_column("fabric_studio.models.col_risk"),
        number_column("fabric_studio.health.col_files"),
        number_column("fabric_studio.models.col_file_limit"),
        text_column("fabric_studio.health.col_findings"),
    ];
    let cells = rows
        .0
        .iter()
        .map(|(table, entity, files, limit, risk, findings)| {
            vec![
                CellValue::String(table.clone()),
                CellValue::String(entity.clone()),
                CellValue::String(risk.clone()),
                number_cell(*files),
                number_cell(*limit),
                CellValue::String(findings.clone()),
            ]
        })
        .collect();
    let set = crate::tool_dialog::ToolQuerySet {
        columns,
        rows: cells,
    };
    crate::tool_dialog::build_result_grid(&set, cx)
}

impl FabricStudioView {
    pub(super) fn load_model_direct_lake(&mut self, cx: &mut Context<Self>) {
        // A capacity list that failed is asked for again.
        if matches!(self.panels.models.capacities, Load::Failed(_)) {
            self.panels.models.capacities = Load::NotLoaded;
        }
        self.load_model_capacities(cx);
        self.load_definition_if_needed(cx);
        cx.notify();
    }

    /// Asks the model whether its tables run in Direct Lake mode.
    fn load_model_traits(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        if matches!(self.panels.models.traits.get(&key), Some(Load::Loading)) {
            return;
        }
        if self.state.is_sample() {
            let view = TraitsView {
                tables: sample_models::sample_table_traits(),
                read_at: Utc::now(),
            };
            self.panels.models.traits.insert(key, Load::Ready(view));
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels.models.traits.insert(key.clone(), Load::Loading);
            let asked = key.clone();
            self.with_token_for_scope(
                Plane::PowerBi.scope(),
                Op::Panel(Section::Models),
                cx,
                async move |live, _progress| {
                    let client = live.client_for(Plane::PowerBi);
                    client.model_table_traits(&asked).await
                },
                move |this, result, _cx| {
                    let load = match result {
                        Ok(Ok(tables)) => Load::Ready(TraitsView {
                            tables,
                            read_at: Utc::now(),
                        }),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    this.panels.models.traits.insert(key, load);
                },
            );
            cx.notify();
        }
    }

    fn model_direct_lake_report(
        &self,
        key: &ResourceKey,
        def: &DecodedDefinition,
    ) -> Option<DirectLakeReport> {
        Some(crate::fabric_studio::table_health::audit_models(
            self.state.inventory.ready()?,
            &[(key.clone(), def.clone())],
            self.panels
                .models
                .capacities
                .ready()
                .map_or(&[], Vec::as_slice),
            &self.read_tables(),
        ))
    }

    /// The last answer of the model itself, kept apart from the estimate.
    fn render_model_traits(&self, key: &ResourceKey) -> Option<Div> {
        let lines = match self.panels.models.traits.get(key)? {
            Load::NotLoaded => return None,
            Load::Loading => vec![dim_line(t("fabric_studio.models.traits_loading"))],
            Load::Failed(f) => vec![warning_line(tf(
                "fabric_studio.models.traits_failed",
                &[("reason", failure_line(f))],
            ))],
            Load::Ready(view) if view.tables.is_empty() => {
                vec![dim_line(t("fabric_studio.models.traits_empty"))]
            }
            Load::Ready(view) => {
                let mut lines = vec![dim_line(tf(
                    "fabric_studio.models.traits_time",
                    &[("time", utc(view.read_at))],
                ))];
                let direct = view
                    .tables
                    .iter()
                    .filter(|t| t.falls_back() == Some(false))
                    .count();
                if direct > 0 {
                    lines.push(dim_line(tf(
                        "fabric_studio.models.traits_direct",
                        &[("count", direct), ("total", view.tables.len())],
                    )));
                }
                lines.extend(
                    view.tables
                        .iter()
                        .filter(|t| t.falls_back() != Some(false))
                        .map(|table| {
                            let name = table.table.clone().unwrap_or_else(|| "?".into());
                            match &table.fallback {
                                Some(reason) => warning_line(tf(
                                    "fabric_studio.models.traits_fallback",
                                    &[("table", &name), ("reason", reason)],
                                )),
                                None => dim_line(tf(
                                    "fabric_studio.models.traits_silent",
                                    &[("table", name)],
                                )),
                            }
                        }),
                );
                lines
            }
        };
        Some(div().flex().flex_col().gap(s(2.0)).children(lines))
    }

    pub(super) fn render_model_direct_lake(
        &mut self,
        model: &Item,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = model.key.clone();
        let start = primary_button(
            Button::new("fabric-models-direct-lake")
                .small()
                .label(t("fabric_studio.models.check_limits"))
                .on_click(cx.listener(|this, _, _, cx| this.load_model_direct_lake(cx))),
            false,
        );
        let def = match self.model_definition(
            &key,
            t("fabric_studio.models.direct_lake_title"),
            t("fabric_studio.models.direct_lake_body"),
            start,
            cx,
        ) {
            Ok(def) => def,
            Err(instead) => return instead,
        };
        // The definition may have been read in another section.
        self.load_model_capacities(cx);
        let Some(report) = self.model_direct_lake_report(&key, &def) else {
            return div().into_any_element();
        };
        let Some(check) = report.models.first() else {
            return self.render_center_state(
                ICON,
                t("fabric_studio.models.not_direct_lake_title"),
                t("fabric_studio.models.not_direct_lake_body"),
                None,
            );
        };
        let size = match (&check.sku, &self.panels.models.capacities) {
            (Some(sku), _) => sku.clone(),
            (None, Load::Loading) => t("fabric_studio.models.blocked_capacity"),
            (None, _) => t("fabric_studio.models.capacity_unknown"),
        };
        let limits = check.limits.map(|l| {
            tf(
                "fabric_studio.models.limits_line",
                &[
                    ("files", l.max_parquet_files_per_table.to_string()),
                    ("groups", l.max_row_groups_per_table.to_string()),
                    ("rows", l.max_rows_per_table_millions.to_string()),
                ],
            )
        });
        let disk = check.disk_bytes_estimate.map(|bytes| {
            match check.limits.and_then(|l| l.max_model_size_on_disk_gb) {
                Some(gb) => tf(
                    "fabric_studio.models.disk_with_limit",
                    &[("size", megabytes(bytes)), ("limit", gb.to_string())],
                ),
                None => tf(
                    "fabric_studio.models.disk_size",
                    &[("size", megabytes(bytes))],
                ),
            }
        });
        let ask = {
            let key = key.clone();
            Button::new("fabric-models-traits")
                .small()
                .label(t("fabric_studio.models.check_now"))
                .tooltip(t("fabric_studio.models.check_now_tooltip"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.load_model_traits(key.clone(), cx);
                }))
        };
        let markdown = direct_lake_to_markdown(&report);
        let top = tab_top()
            .child(
                button_row()
                    .child(primary_button(
                        ask,
                        self.panels
                            .models
                            .traits
                            .get(&key)
                            .is_some_and(Load::is_loading),
                    ))
                    .child(
                        Button::new("fabric-models-traits-query")
                            .small()
                            .outline()
                            .label(t("fabric_studio.models.copy_query"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.copy(
                                    TABLE_TRAITS_QUERY.into(),
                                    "fabric_studio.notices.copied",
                                    cx,
                                );
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("fabric-models-direct-lake-md")
                            .small()
                            .outline()
                            .label(t("fabric_studio.health.copy_markdown"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy(markdown.clone(), "fabric_studio.notices.copied", cx);
                            })),
                    ),
            )
            .children(self.render_model_traits(&key))
            .child(dim_line(tf(
                "fabric_studio.models.capacity_size",
                &[("size", size)],
            )))
            .child(dim_line(effect_text(check)))
            .children(limits.map(dim_line))
            .children(disk.map(|line| {
                if check.size_over_limit() {
                    warning_line(line)
                } else {
                    dim_line(line)
                }
            }))
            .child(dim_line(t("fabric_studio.models.not_checked_note")))
            .child(
                button_row()
                    .child(dim_line(tf(
                        "fabric_studio.models.limits_source",
                        &[("date", GUARDRAILS_CHECKED_ON)],
                    )))
                    .child(
                        Button::new("fabric-models-limits-url")
                            .xsmall()
                            .ghost()
                            .label(t("fabric_studio.models.limits_link"))
                            .tooltip(GUARDRAILS_SOURCE_URL)
                            .on_click(|_, _, cx| cx.open_url(GUARDRAILS_SOURCE_URL)),
                    ),
            );
        let rows: TableRows = (
            report
                .audits
                .iter()
                .map(|a| {
                    let findings: Vec<String> =
                        a.findings.iter().map(|f| finding_text(*f)).collect();
                    (
                        a.table_name.clone(),
                        a.entity_name.clone(),
                        a.file_count,
                        a.file_limit,
                        risk_text(a.risk),
                        findings.join(" "),
                    )
                })
                .collect(),
            crate::localization::chrome_revision(),
        );
        let grid = self
            .panels
            .models
            .direct_lake_grid
            .get_or_build(rows.clone(), || table_grid(&rows, cx));
        tab_page(top, div().size_full().children(grid).into_any_element())
    }
}
