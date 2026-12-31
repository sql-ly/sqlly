//! Two read-only checks of what a deployment left behind: Direct Lake models
//! that still read another stage's data, and what every library variable is
//! in each stage.

use sqlly_fabric::devops::Coverage;
use sqlly_fabric::devops::repoint::{LakeSource, SourceFinding, Verdict};
use sqlly_fabric::devops::variables::{StageValue, VariableRow, variable_rows};

use super::source_control::primary_or_outline;
use super::*;

pub(super) struct VariableTable {
    /// Workspace ids and names, in stage order.
    workspaces: Vec<(String, String)>,
    rows: Vec<VariableRow>,
    coverage: Coverage,
}

pub(super) struct ModelsTab {
    sources: Load<(Vec<SourceFinding>, Coverage)>,
    variables: Load<VariableTable>,
    source_grid: TextGrid,
    variable_grid: TextGrid,
}

impl Default for ModelsTab {
    fn default() -> Self {
        Self {
            sources: Load::NotLoaded,
            variables: Load::NotLoaded,
            source_grid: Default::default(),
            variable_grid: Default::default(),
        }
    }
}

fn verdict_text(finding: &SourceFinding) -> String {
    match &finding.verdict {
        Verdict::SameWorkspace => t("fabric_studio.devops.source_ok"),
        Verdict::WrongStage {
            actual,
            actual_stage,
            ..
        } => tf(
            "fabric_studio.devops.source_wrong_stage",
            &[
                ("item", actual.display_name.as_str()),
                ("stage", actual_stage.as_str()),
            ],
        ),
        Verdict::OtherWorkspace { actual } => tf(
            "fabric_studio.devops.source_other_workspace",
            &[("item", actual.display_name.as_str())],
        ),
        Verdict::NotFound => t("fabric_studio.devops.source_not_found"),
        Verdict::Unreadable => t("fabric_studio.devops.source_unreadable"),
    }
}

/// What to do about a model that reads the wrong stage. The two kinds of
/// Direct Lake are fixed in different ways.
fn fix_text(finding: &SourceFinding) -> String {
    let Verdict::WrongStage { expected, .. } = &finding.verdict else {
        return String::new();
    };
    let target = match expected {
        Some(item) => tf(
            "fabric_studio.devops.fix_target",
            &[("item", item.display_name.as_str())],
        ),
        None => t("fabric_studio.devops.fix_no_target"),
    };
    let how = match &finding.source {
        LakeSource::Sql { .. } => t("fabric_studio.devops.fix_sql"),
        _ => t("fabric_studio.devops.fix_onelake"),
    };
    format!("{target} {how}")
}

fn source_text(source: &LakeSource) -> String {
    match source {
        LakeSource::Sql { server, database } => tf(
            "fabric_studio.devops.source_sql",
            &[("source", format!("{server} / {database}").as_str())],
        ),
        LakeSource::OneLake { workspace, item } => tf(
            "fabric_studio.devops.source_onelake",
            &[("source", format!("{workspace} / {item}").as_str())],
        ),
        LakeSource::Unreadable => String::new(),
    }
}

fn stage_value_text(value: &StageValue) -> String {
    match value {
        StageValue::Value {
            value,
            from_set: true,
        } => value.clone(),
        StageValue::Value {
            value,
            from_set: false,
        } => tf(
            "fabric_studio.devops.value_default",
            &[("value", value.as_str())],
        ),
        StageValue::DefaultOnly(value) => tf(
            "fabric_studio.devops.value_set_unknown",
            &[("value", value.as_str())],
        ),
        StageValue::MissingVariable => t("fabric_studio.devops.value_no_variable"),
        StageValue::MissingLibrary => t("fabric_studio.devops.value_no_library"),
    }
}

/// What the check left out, so it never looks complete when it is not.
fn coverage_lines(coverage: &Coverage) -> Vec<Line> {
    let mut lines = Vec::new();
    if !coverage.unread.is_empty() {
        let names: Vec<String> = coverage
            .unread
            .iter()
            .map(|(name, why)| format!("{name} ({})", t(listing_failure_key(*why))))
            .collect();
        lines.push(Line::new(
            Severity::Warning,
            tf(
                "fabric_studio.devops.coverage_unread",
                &[("items", name_list(&names).as_str())],
            ),
        ));
    }
    if coverage.left_out > 0 {
        lines.push(Line::new(
            Severity::Warning,
            tf(
                "fabric_studio.devops.coverage_left_out",
                &[("count", coverage.left_out.to_string().as_str())],
            ),
        ));
    }
    lines
}

impl FabricStudioView {
    /// The picked workspace and the other stages of its deployment pipeline,
    /// in stage order.
    fn stage_workspaces(&self) -> Vec<(String, String)> {
        let Some((id, name)) = self.devops_workspace() else {
            return Vec::new();
        };
        let stages = &self.state.envs.assignments;
        let Some(own) = stages.get(&id.to_lowercase()) else {
            return vec![(id, name)];
        };
        let Some(inv) = self.state.inventory.ready() else {
            return Vec::new();
        };
        let mut found: Vec<(u32, String, String)> = inv
            .workspaces
            .iter()
            .filter_map(|w| {
                let stage = stages.get(&w.id.to_lowercase())?;
                (stage.pipeline_id == own.pipeline_id).then(|| {
                    (
                        stage.order,
                        w.id.clone(),
                        format!("{} ({})", w.display_name, stage.stage_name),
                    )
                })
            })
            .collect();
        found.sort();
        found.into_iter().map(|(_, id, name)| (id, name)).collect()
    }

    pub(super) fn load_model_sources(&mut self, cx: &mut Context<Self>) {
        let Some((id, _)) = self.devops_workspace() else {
            return;
        };
        if self.state.is_sample() {
            let tenant = sqlly_fabric::sample::sample_tenant(Utc::now());
            let findings: Vec<SourceFinding> = sqlly_fabric::devops::sample::model_sources(&tenant)
                .into_iter()
                .filter(|f| f.model.workspace_id == id)
                .collect();
            self.panels.devops.models.sources = Load::Ready((findings, Coverage::default()));
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(inv) = self.state.inventory.ready().cloned() else {
                return;
            };
            let stages = self.state.envs.assignments.clone();
            self.panels.devops.models.sources = Load::Loading;
            cx.notify();
            let ws = id.clone();
            self.with_token(
                Op::Panel(Section::DevOps),
                cx,
                async move |live, progress| {
                    live.client()
                        .check_model_sources(&ws, &inv, &stages, |done, total| {
                            progress.set(done, total)
                        })
                        .await
                },
                move |this, result, _cx| {
                    if !this.devops_workspace_is(&id) {
                        return;
                    }
                    this.panels.devops.models.sources = match result {
                        Ok(found) => Load::Ready(found),
                        Err(f) => Load::Failed(f),
                    };
                },
            );
        }
    }

    pub(super) fn load_variables(&mut self, cx: &mut Context<Self>) {
        let workspaces = self.stage_workspaces();
        let ids: Vec<String> = workspaces.iter().map(|(id, _)| id.clone()).collect();
        if ids.is_empty() {
            return;
        }
        if self.state.is_sample() {
            let rows = variable_rows(
                &ids,
                &sqlly_fabric::devops::sample::variable_libraries(),
                &sqlly_fabric::devops::sample::variable_uses(),
            );
            self.panels.devops.models.variables = Load::Ready(VariableTable {
                workspaces,
                rows,
                coverage: Coverage::default(),
            });
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(inv) = self.state.inventory.ready().cloned() else {
                return;
            };
            let Some((picked, _)) = self.devops_workspace() else {
                return;
            };
            self.panels.devops.models.variables = Load::Loading;
            cx.notify();
            self.with_token(
                Op::Panel(Section::DevOps),
                cx,
                async move |live, progress| {
                    live.client()
                        .read_variables(&ids, &inv, |done, total| progress.set(done, total))
                        .await
                },
                move |this, result, _cx| {
                    if !this.devops_workspace_is(&picked) {
                        return;
                    }
                    this.panels.devops.models.variables = match result {
                        Ok((rows, coverage)) => Load::Ready(VariableTable {
                            workspaces,
                            rows,
                            coverage,
                        }),
                        Err(f) => Load::Failed(f),
                    };
                },
            );
        }
    }

    /// Without the pipelines SQLLY cannot tell which workspaces are stages
    /// of each other.
    fn pipelines_hint(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.state.envs.pipelines.ready().is_some() {
            return None;
        }
        let loading = self.state.envs.pipelines.is_loading();
        Some(
            toolbar()
                .child(hint(t("fabric_studio.devops.stages_unknown")))
                .child(
                    Button::new("fabric-devops-load-pipelines")
                        .small()
                        .outline()
                        .label(t("fabric_studio.environments.load_button"))
                        .disabled(loading)
                        .on_click(cx.listener(|this, _, _, cx| this.load_pipelines(cx))),
                ),
        )
    }

    pub(super) fn render_model_sources(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.panels.devops.models;
        let bar = toolbar()
            .child(self.devops_workspace_picker())
            .child(primary_or_outline(
                Button::new("fabric-sources-check")
                    .small()
                    .label(t("fabric_studio.devops.sources_check"))
                    .disabled(tab.sources.is_loading())
                    .on_click(cx.listener(|this, _, _, cx| this.load_model_sources(cx))),
                tab.sources.ready().is_none(),
            ));
        let body = match &tab.sources {
            Load::NotLoaded => self.render_center_state(
                ICON,
                t("fabric_studio.devops.sources_not_loaded_title"),
                t("fabric_studio.devops.sources_not_loaded_body"),
                None,
            ),
            Load::Loading => self.devops_loading(),
            Load::Failed(f) => self.render_failure(f, RetryTarget::Panel(Section::DevOps), cx),
            Load::Ready((findings, coverage)) => {
                let wrong = findings
                    .iter()
                    .filter(|f| matches!(f.verdict, Verdict::WrongStage { .. }))
                    .count();
                let mut lines = coverage_lines(coverage);
                if wrong > 0 {
                    lines.insert(
                        0,
                        Line::new(
                            Severity::Error,
                            tf(
                                "fabric_studio.devops.sources_wrong",
                                &[("count", wrong.to_string().as_str())],
                            ),
                        ),
                    );
                }
                let empty = findings.is_empty().then(|| {
                    self.render_pane_empty(
                        t("fabric_studio.devops.sources_none_title"),
                        t("fabric_studio.devops.sources_none_body"),
                    )
                });
                let rows: Vec<Vec<String>> = findings
                    .iter()
                    .map(|f| {
                        vec![
                            f.model_name.clone(),
                            f.expression.clone(),
                            verdict_text(f),
                            fix_text(f),
                            source_text(&f.source),
                        ]
                    })
                    .collect();
                let grid = (!rows.is_empty())
                    .then(|| {
                        text_grid(
                            &tab.source_grid,
                            vec![
                                (t("fabric_studio.devops.col_model"), 180.0),
                                (t("fabric_studio.devops.col_expression"), 150.0),
                                (t("fabric_studio.devops.col_reads_from"), 300.0),
                                (t("fabric_studio.devops.col_fix"), 460.0),
                                (t("fabric_studio.devops.col_source"), 420.0),
                            ],
                            rows,
                            cx,
                        )
                    })
                    .flatten();
                results(lines, empty, grid)
            }
        };
        let pipelines = self.pipelines_hint(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .children(pipelines)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    pub(super) fn render_variables(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.panels.devops.models;
        let bar = toolbar()
            .child(self.devops_workspace_picker())
            .child(primary_or_outline(
                Button::new("fabric-variables-load")
                    .small()
                    .label(t("fabric_studio.devops.variables_load"))
                    .disabled(tab.variables.is_loading())
                    .on_click(cx.listener(|this, _, _, cx| this.load_variables(cx))),
                tab.variables.ready().is_none(),
            ));
        let body = match &tab.variables {
            Load::NotLoaded => self.render_center_state(
                ICON,
                t("fabric_studio.devops.variables_not_loaded_title"),
                t("fabric_studio.devops.variables_not_loaded_body"),
                None,
            ),
            Load::Loading => self.devops_loading(),
            Load::Failed(f) => self.render_failure(f, RetryTarget::Panel(Section::DevOps), cx),
            Load::Ready(table) => {
                let ids: Vec<String> = table.workspaces.iter().map(|(id, _)| id.clone()).collect();
                let broken = table.rows.iter().filter(|r| r.is_broken(&ids)).count();
                let mut lines = coverage_lines(&table.coverage);
                if broken > 0 {
                    lines.insert(
                        0,
                        Line::new(
                            Severity::Error,
                            tf(
                                "fabric_studio.devops.variables_broken",
                                &[("count", broken.to_string().as_str())],
                            ),
                        ),
                    );
                }
                let empty = table.rows.is_empty().then(|| {
                    self.render_pane_empty(
                        t("fabric_studio.devops.variables_none_title"),
                        t("fabric_studio.devops.variables_none_body"),
                    )
                });
                let mut headers = vec![
                    (t("fabric_studio.devops.col_library"), 150.0),
                    (t("fabric_studio.devops.col_variable"), 160.0),
                ];
                headers.extend(
                    table
                        .workspaces
                        .iter()
                        .map(|(_, name)| (name.clone(), 220.0)),
                );
                headers.push((t("fabric_studio.devops.col_used_by"), 420.0));
                let rows: Vec<Vec<String>> = table
                    .rows
                    .iter()
                    .map(|r| {
                        let mut cells = vec![r.library.clone(), r.variable.clone()];
                        cells.extend(r.values.iter().map(stage_value_text));
                        cells.push(self.uses_text(r));
                        cells
                    })
                    .collect();
                let grid = (!rows.is_empty())
                    .then(|| text_grid(&tab.variable_grid, headers, rows, cx))
                    .flatten();
                results(lines, empty, grid)
            }
        };
        let pipelines = self.pipelines_hint(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .children(pipelines)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// "LoadSales in Sales Dev, …"
    fn uses_text(&self, row: &VariableRow) -> String {
        let inv = self.state.inventory.ready();
        let mut uses: Vec<String> = row
            .uses
            .iter()
            .map(|u| {
                let workspace = inv
                    .and_then(|i| i.workspace(&u.item.workspace_id))
                    .map_or(u.item.workspace_id.as_str(), |w| w.display_name.as_str());
                tf(
                    "fabric_studio.devops.used_in",
                    &[("item", u.item_name.as_str()), ("workspace", workspace)],
                )
            })
            .collect();
        uses.dedup();
        uses.join(", ")
    }
}

fn results(
    lines: Vec<Line>,
    empty: Option<AnyElement>,
    grid: Option<Entity<SqllyDataTable>>,
) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(s(8.0))
        .px(s(16.0))
        .py(s(12.0))
        .children(lines.iter().map(render_line))
        .children(empty)
        .child(div().flex_1().min_h_0().children(grid))
        .into_any_element()
}
