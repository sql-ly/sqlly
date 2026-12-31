//! Deploying items to the next stage of a deployment pipeline: pick items,
//! check their tables for possible data loss, then deploy.

use std::collections::BTreeSet;

use gpui_component::checkbox::Checkbox;
use sqlly_fabric::deployment::{PipelineStage, StageItem};
use sqlly_fabric::devops::deploy::{
    DeployRefusal, ItemCheck, MAX_ITEMS, MAX_NOTE_CHARS, Unchecked, plan_deploy,
};
use sqlly_fabric::devops::warehouse_schema::LossReason;

use super::*;

pub(super) enum Review {
    None,
    Loading,
    Ready(Box<DeployReview>),
    Refused(DeployRefusal),
    Failed(Failure),
}

pub(super) struct DeployTab {
    /// Position of the stage to deploy from.
    source: usize,
    /// The pipeline and stage `picked` belongs to.
    picked_in: Option<(String, usize)>,
    picked: BTreeSet<String>,
    review: Review,
    pub(super) note: Entity<InputState>,
    grid: TextGrid,
}

impl DeployTab {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        Self {
            source: 0,
            picked_in: None,
            picked: BTreeSet::new(),
            review: Review::None,
            note: text_field("fabric_studio.devops.deploy_note_placeholder", window, cx),
            grid: Default::default(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.source = 0;
        self.picked_in = None;
        self.picked.clear();
        self.review = Review::None;
    }
}

/// The two stages and what each holds.
struct Stages {
    pipeline_id: String,
    source: PipelineStage,
    target: PipelineStage,
    source_items: Vec<StageItem>,
    target_items: Vec<StageItem>,
    /// Fabric listed every item of the source stage.
    complete: bool,
}

fn loss_text(reason: &LossReason) -> String {
    match reason {
        LossReason::ColumnRemoved { column } => tf(
            "fabric_studio.devops.loss_column_removed",
            &[("column", column.as_str())],
        ),
        LossReason::TypeChanged { column, from, to } => tf(
            "fabric_studio.devops.loss_type_changed",
            &[
                ("column", column.as_str()),
                ("from", from.as_str()),
                ("to", to.as_str()),
            ],
        ),
        LossReason::BecameRequired { column } => tf(
            "fabric_studio.devops.loss_became_required",
            &[("column", column.as_str())],
        ),
        LossReason::Rebuilt { column } => tf(
            "fabric_studio.devops.loss_rebuilt",
            &[("column", column.as_str())],
        ),
        LossReason::RequiredColumnAdded { column } => tf(
            "fabric_studio.devops.loss_required_added",
            &[("column", column.as_str())],
        ),
    }
}

fn unchecked_text(why: &Unchecked) -> String {
    match why {
        Unchecked::Unreadable(kind) => t(listing_failure_key(*kind)),
        Unchecked::NoScripts => t("fabric_studio.devops.unchecked_no_scripts"),
        Unchecked::TypeNotDescribed => t("fabric_studio.devops.unchecked_not_described"),
        Unchecked::UnknownType => t("fabric_studio.devops.unchecked_unknown_type"),
    }
}

/// One row per table that may lose data and one per thing that could not be
/// checked: item, table, why.
fn risk_rows(review: &DeployReview) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = review
        .risks()
        .map(|(item, risk)| {
            let why: Vec<String> = risk.reasons.iter().map(loss_text).collect();
            vec![
                t("fabric_studio.devops.risk_may_lose"),
                item.to_string(),
                risk.table.clone(),
                why.join("; "),
            ]
        })
        .collect();
    for item in &review.items {
        let name = &item.source.display_name;
        match &item.check {
            ItemCheck::NoTables => {}
            ItemCheck::Compared(check) => rows.extend(check.unread.iter().map(|file| {
                vec![
                    t("fabric_studio.devops.risk_not_checked"),
                    name.clone(),
                    file.clone(),
                    t("fabric_studio.devops.unchecked_file"),
                ]
            })),
            ItemCheck::Unchecked(why) => rows.push(vec![
                t("fabric_studio.devops.risk_not_checked"),
                name.clone(),
                String::new(),
                unchecked_text(why),
            ]),
        }
    }
    rows
}

fn refusal_text(refusal: &DeployRefusal) -> String {
    match refusal {
        DeployRefusal::NothingSelected => t("fabric_studio.devops.refuse_nothing_selected"),
        DeployRefusal::TooManyItems(count) => tf(
            "fabric_studio.devops.refuse_too_many_items",
            &[
                ("count", count.to_string().as_str()),
                ("limit", MAX_ITEMS.to_string().as_str()),
            ],
        ),
        DeployRefusal::NoteTooLong(length) => tf(
            "fabric_studio.devops.refuse_note",
            &[
                ("length", length.to_string().as_str()),
                ("limit", MAX_NOTE_CHARS.to_string().as_str()),
            ],
        ),
        DeployRefusal::NotNextStage => t("fabric_studio.devops.refuse_not_next_stage"),
        DeployRefusal::NoWorkspace(stage) => tf(
            "fabric_studio.devops.refuse_no_workspace",
            &[("stage", stage.as_str())],
        ),
        DeployRefusal::ItemsGone(count) => tf(
            "fabric_studio.devops.refuse_items_gone",
            &[("count", count.to_string().as_str())],
        ),
        DeployRefusal::IncompleteListing => t("fabric_studio.devops.refuse_incomplete"),
        DeployRefusal::Api(e) => api_error_line(e),
    }
}

fn confirm_lines(review: &DeployReview) -> Vec<Line> {
    let mut lines = vec![Line::new(
        Severity::Info,
        tf(
            "fabric_studio.devops.deploy_effect",
            &[
                ("count", review.items.len().to_string().as_str()),
                ("source", review.source.display_name.as_str()),
                ("target", review.target.display_name.as_str()),
            ],
        ),
    )];
    let names = |replaces: bool| -> Vec<String> {
        review
            .items
            .iter()
            .filter(|i| i.target.is_some() == replaces)
            .map(|i| i.source.display_name.clone())
            .collect()
    };
    for (names, key) in [
        (names(true), "fabric_studio.devops.deploy_replaces"),
        (names(false), "fabric_studio.devops.deploy_creates"),
    ] {
        if !names.is_empty() {
            lines.push(Line::new(
                Severity::Info,
                tf(key, &[("items", names.join(", ").as_str())]),
            ));
        }
    }
    for (item, risk) in review.risks() {
        let why: Vec<String> = risk.reasons.iter().map(loss_text).collect();
        lines.push(Line::new(
            Severity::Error,
            tf(
                "fabric_studio.devops.deploy_risk_line",
                &[
                    ("table", risk.table.as_str()),
                    ("item", item),
                    ("why", why.join("; ").as_str()),
                ],
            ),
        ));
    }
    for row in risk_rows(review).into_iter().skip(review.risks().count()) {
        lines.push(Line::new(
            Severity::Warning,
            tf(
                "fabric_studio.devops.deploy_unchecked_line",
                &[
                    ("item", [row[1].as_str(), row[2].as_str()].join(" ").trim()),
                    ("why", row[3].as_str()),
                ],
            ),
        ));
    }
    if review.items.iter().any(|i| i.pair_is_guess) {
        lines.push(Line::new(
            Severity::Warning,
            t("fabric_studio.devops.deploy_guess"),
        ));
    }
    lines
}

impl FabricStudioView {
    /// The picked source stage and the next one; `None` until both stages
    /// and their items were read.
    fn devops_stages(&self) -> Option<Result<Stages, String>> {
        let envs = &self.state.envs;
        let (stages, detail) = (envs.stages()?, envs.detail()?);
        let at = self
            .panels
            .devops
            .deploy
            .source
            .min(stages.len().saturating_sub(2));
        let (source, target) = (stages.get(at)?, stages.get(at + 1)?);
        let items = |stage: &PipelineStage| -> Result<(Vec<StageItem>, bool), String> {
            if stage.workspace_id.is_none() {
                return Err(refusal_text(&DeployRefusal::NoWorkspace(
                    stage.display_name.clone(),
                )));
            }
            match detail.stage_items.iter().find(|i| i.stage_id == stage.id) {
                Some(found) => match &found.items {
                    Ok(listing) => Ok((listing.items.clone(), listing.complete)),
                    Err(e) => Err(api_error_line(e)),
                },
                None => Err(refusal_text(&DeployRefusal::IncompleteListing)),
            }
        };
        Some(items(source).and_then(|(source_items, complete)| {
            Ok(Stages {
                pipeline_id: detail.pipeline_id.clone(),
                source: source.clone(),
                target: target.clone(),
                source_items,
                target_items: items(target)?.0,
                complete,
            })
        }))
    }

    /// Picks belong to one stage of one pipeline; another one starts empty.
    fn sync_deploy_picks(&mut self) {
        let at = self
            .state
            .envs
            .selected
            .clone()
            .map(|id| (id, self.panels.devops.deploy.source));
        let tab = &mut self.panels.devops.deploy;
        if tab.picked_in != at {
            tab.picked_in = at;
            tab.picked.clear();
            tab.review = Review::None;
        }
    }

    pub(super) fn review_devops_deployment(&mut self, cx: &mut Context<Self>) {
        let Some(Ok(stages)) = self.devops_stages() else {
            return;
        };
        let picked = self.panels.devops.deploy.picked.clone();
        if self.state.is_sample() {
            self.panels.devops.deploy.review =
                Review::Ready(Box::new(sqlly_fabric::devops::sample::deploy_review(
                    &stages.pipeline_id,
                    &stages.source,
                    &stages.target,
                    &stages.source_items,
                    &stages.target_items,
                    &picked,
                )));
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.panels.devops.deploy.review = Review::Loading;
            cx.notify();
            let asked = picked.clone();
            let at = self.panels.devops.deploy.picked_in.clone();
            self.with_token(
                Op::Panel(Section::DevOps),
                cx,
                async move |live, _progress| {
                    live.client()
                        .review_deployment(
                            &stages.pipeline_id,
                            &stages.source.id,
                            &stages.target.id,
                            &picked,
                        )
                        .await
                },
                move |this, result, _cx| {
                    let tab = &mut this.panels.devops.deploy;
                    if tab.picked != asked || tab.picked_in != at {
                        return;
                    }
                    tab.review = match result {
                        Ok(Ok(review)) => Review::Ready(Box::new(review)),
                        Ok(Err(DeployRefusal::Api(e))) => Review::Failed(Failure::Api(e)),
                        Ok(Err(refusal)) => Review::Refused(refusal),
                        Err(f) => Review::Failed(f),
                    };
                },
            );
        }
    }

    fn ask_deploy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &self.panels.devops.deploy;
        let Review::Ready(review) = &tab.review else {
            return;
        };
        let note = tab.note.read(cx).value().trim().to_string();
        match plan_deploy(review, &note) {
            Ok(plan) => {
                let confirm = Confirm {
                    plan,
                    lines: confirm_lines(review),
                    title: tf(
                        "fabric_studio.devops.deploy_title",
                        &[("target", review.target_name())],
                    ),
                    button: t("fabric_studio.devops.deploy_button"),
                    action: Action::Deploy(DeployReview::clone(review)),
                    sending: false,
                };
                self.open_devops_confirm(confirm, window, cx);
            }
            Err(refusal) => {
                self.panels.devops.outcome =
                    Some(Line::new(Severity::Warning, refusal_text(&refusal)));
                cx.notify();
            }
        }
    }

    pub(super) fn render_deploy(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_deploy_picks();
        let pipelines = match &self.state.envs.pipelines {
            Load::NotLoaded => {
                let load = Button::new("fabric-deploy-load")
                    .label(t("fabric_studio.environments.load_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.load_pipelines(cx)));
                return self.render_center_state(
                    ICON,
                    t("fabric_studio.environments.not_loaded_title"),
                    t("fabric_studio.devops.deploy_not_loaded_body"),
                    Some(load),
                );
            }
            Load::Loading => return self.devops_loading(),
            Load::Failed(f) => {
                return self.render_failure(f, RetryTarget::Panel(Section::DevOps), cx);
            }
            Load::Ready(inv) if inv.pipelines.is_empty() => {
                return self.render_center_state(
                    ICON,
                    t("fabric_studio.environments.none_title"),
                    t("fabric_studio.environments.none_body"),
                    None,
                );
            }
            Load::Ready(inv) => &inv.pipelines,
        };
        let mut bar = toolbar().child(hint(t("fabric_studio.environments.pipeline_label")));
        for (ix, p) in pipelines.iter().enumerate() {
            let id = p.pipeline.id.clone();
            bar = bar.child(
                Button::new(("fabric-deploy-pipeline", ix))
                    .small()
                    .ghost()
                    .selected(self.state.envs.selected.as_ref() == Some(&id))
                    .label(p.pipeline.display_name.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.panels.devops.deploy.source = 0;
                        this.pick_pipeline(id.clone(), cx);
                    })),
            );
        }
        let body = self.render_deploy_body(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_deploy_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let envs = &self.state.envs;
        let Some(id) = envs.selected.as_ref() else {
            return self.render_center_state(
                ICON,
                t("fabric_studio.devops.deploy_pick_title"),
                t("fabric_studio.devops.deploy_pick_body"),
                None,
            );
        };
        if envs.stages().is_some_and(|st| st.len() < 2) {
            return self.render_center_state(
                ICON,
                t("fabric_studio.devops.deploy_one_stage"),
                String::new(),
                None,
            );
        }
        match envs.details.get(id) {
            Some(Load::Loading) => return self.devops_loading(),
            Some(Load::Failed(f)) => return self.render_failure(f, RetryTarget::Nothing, cx),
            Some(Load::Ready(_)) => {}
            Some(Load::NotLoaded) | None => {
                let load = Button::new("fabric-deploy-detail")
                    .label(t("fabric_studio.devops.deploy_read_items"))
                    .on_click(cx.listener(|this, _, _, cx| this.load_selected_detail(cx)));
                return self.render_center_state(
                    ICON,
                    t("fabric_studio.devops.deploy_items_not_read"),
                    String::new(),
                    Some(load),
                );
            }
        }
        let Some(stages) = envs.stages() else {
            return self.render_center_state(
                ICON,
                t("fabric_studio.devops.deploy_no_stages"),
                String::new(),
                None,
            );
        };
        let tab = &self.panels.devops.deploy;
        let mut routes = toolbar();
        for (ix, pair) in stages.windows(2).enumerate() {
            routes = routes.child(
                Button::new(("fabric-deploy-route", ix))
                    .small()
                    .ghost()
                    .selected(tab.source.min(stages.len() - 2) == ix)
                    .label(format!(
                        "{} \u{2192} {}",
                        pair[0].display_name, pair[1].display_name
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.panels.devops.deploy.source = ix;
                        cx.notify();
                    })),
            );
        }
        let content = match self.devops_stages() {
            None => {
                self.render_pane_empty(t("fabric_studio.devops.deploy_no_stages"), String::new())
            }
            Some(Err(why)) => {
                self.render_pane_empty(t("fabric_studio.devops.deploy_not_possible"), why)
            }
            Some(Ok(stages)) => self.render_deploy_items(stages, cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(routes)
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }

    fn render_deploy_items(&self, stages: Stages, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.panels.devops.deploy;
        let picked = tab.picked.len();
        if stages.source_items.is_empty() {
            return self
                .render_pane_empty(t("fabric_studio.devops.deploy_stage_empty"), String::new());
        }
        let all: BTreeSet<String> = stages
            .source_items
            .iter()
            .map(|i| i.item_id.clone())
            .collect();
        let all_picked = tab.picked == all;
        let select_all = Checkbox::new("fabric-deploy-all")
            .checked(all_picked)
            .label(tf(
                "fabric_studio.devops.deploy_select_all",
                &[("count", all.len().to_string().as_str())],
            ))
            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                let tab = &mut this.panels.devops.deploy;
                tab.picked = if *checked {
                    all.clone()
                } else {
                    BTreeSet::new()
                };
                tab.review = Review::None;
                cx.notify();
            }));
        let items = Rc::new(stages.source_items);
        let list = gpui::uniform_list(
            "fabric-deploy-items",
            items.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                range
                    .filter_map(|ix| Some(this.render_deploy_item(ix, items.get(ix)?, cx)))
                    .collect::<Vec<_>>()
            }),
        )
        .size_full();
        let incomplete =
            (!stages.complete).then(|| hint(refusal_text(&DeployRefusal::IncompleteListing)));
        let loading = matches!(tab.review, Review::Loading);
        let reviewed = matches!(tab.review, Review::Ready(_));
        let check = Button::new("fabric-deploy-check")
            .small()
            .label(tf(
                "fabric_studio.devops.deploy_check",
                &[("count", picked.to_string().as_str())],
            ))
            .on_click(cx.listener(|this, _, _, cx| this.review_devops_deployment(cx)));
        let check = if picked == 0 || loading || reviewed {
            check.outline().disabled(picked == 0 || loading)
        } else {
            check.primary()
        };
        div()
            .size_full()
            .flex()
            .flex_row()
            .child(
                div()
                    .w(relative(0.42))
                    .h_full()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(Theme::border())
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap(s(4.0))
                            .px(s(16.0))
                            .py(s(8.0))
                            .child(select_all)
                            .children(incomplete),
                    )
                    .child(div().flex_1().min_h_0().child(list))
                    .child(div().flex_none().px(s(16.0)).py(s(8.0)).child(check)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.render_deploy_review(cx)),
            )
            .into_any_element()
    }

    fn render_deploy_item(
        &self,
        ix: usize,
        item: &StageItem,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = item.item_id.clone();
        div()
            .h(s(30.0))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .child(
                Checkbox::new(("fabric-deploy-item", ix))
                    .checked(self.panels.devops.deploy.picked.contains(&id))
                    .accessibility_label(item.display_name.clone())
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        let tab = &mut this.panels.devops.deploy;
                        if *checked {
                            tab.picked.insert(id.clone());
                        } else {
                            tab.picked.remove(&id);
                        }
                        // The check covered other items.
                        tab.review = Review::None;
                        cx.notify();
                    })),
            )
            .child(icon(item_icon(&item.item_type), Theme::text_dim()))
            .child(item.display_name.clone())
            .child(hint(item_type_label(&item.item_type)))
            .into_any_element()
    }

    fn render_deploy_review(&self, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.panels.devops.deploy;
        let review = match &tab.review {
            Review::None => {
                return self.render_pane_empty(
                    t("fabric_studio.devops.deploy_check_title"),
                    t("fabric_studio.devops.deploy_check_body"),
                );
            }
            Review::Loading => return self.devops_loading(),
            Review::Failed(f) => {
                return self.render_failure(f, RetryTarget::Panel(Section::DevOps), cx);
            }
            Review::Refused(refusal) => {
                return self.render_pane_empty(
                    t("fabric_studio.devops.deploy_not_possible"),
                    refusal_text(refusal),
                );
            }
            Review::Ready(review) => review,
        };
        let risks = review.risks().count();
        let rows = risk_rows(review);
        let not_checked = rows.len() - risks;
        let compared: usize = review
            .items
            .iter()
            .map(|i| match &i.check {
                ItemCheck::Compared(c) => c.compared,
                _ => 0,
            })
            .sum();
        let kept: Vec<String> = review
            .items
            .iter()
            .filter_map(|i| match &i.check {
                ItemCheck::Compared(c) => Some(c.only_in_target.iter().cloned()),
                _ => None,
            })
            .flatten()
            .collect();
        let summary = [
            (risks > 0).then(|| {
                Line::new(
                    Severity::Error,
                    tf(
                        "fabric_studio.devops.check_risks",
                        &[("count", risks.to_string().as_str())],
                    ),
                )
            }),
            (not_checked > 0).then(|| {
                Line::new(
                    Severity::Warning,
                    tf(
                        "fabric_studio.devops.check_not_checked",
                        &[("count", not_checked.to_string().as_str())],
                    ),
                )
            }),
            (rows.is_empty()).then(|| {
                Line::new(
                    Severity::Info,
                    tf(
                        "fabric_studio.devops.check_clean",
                        &[("count", compared.to_string().as_str())],
                    ),
                )
            }),
            (!kept.is_empty()).then(|| {
                Line::new(
                    Severity::Info,
                    tf(
                        "fabric_studio.devops.check_kept",
                        &[("tables", name_list(&kept).as_str())],
                    ),
                )
            }),
        ];
        let grid = (!rows.is_empty())
            .then(|| {
                text_grid(
                    &tab.grid,
                    vec![
                        (t("fabric_studio.devops.col_result"), 130.0),
                        (t("fabric_studio.devops.col_item"), 160.0),
                        (t("fabric_studio.devops.col_table"), 180.0),
                        (t("fabric_studio.devops.col_why"), 420.0),
                    ],
                    rows,
                    cx,
                )
            })
            .flatten();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(s(8.0))
            .px(s(16.0))
            .py(s(12.0))
            .children(summary.iter().flatten().map(render_line))
            .child(hint(t("fabric_studio.devops.check_blocks_note")))
            .child(div().flex_1().min_h_0().children(grid))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .child(div().flex_1().child(Input::new(&tab.note).small()))
                    .child(
                        Button::new("fabric-deploy-ask")
                            .small()
                            .primary()
                            .label(tf(
                                "fabric_studio.devops.deploy_to",
                                &[("target", review.target_name())],
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.ask_deploy(window, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dialog_names_every_table_that_may_lose_data() {
        let tenant = sqlly_fabric::sample::sample_tenant(Utc::now());
        let inv = &tenant.deployment.inventory;
        let stages = inv.pipelines[0].stages.as_ref().unwrap();
        let items = &tenant.deployment.details[0].stage_items[0]
            .items
            .as_ref()
            .unwrap()
            .items;
        let picked = items.iter().map(|i| i.item_id.clone()).collect();
        let review = sqlly_fabric::devops::sample::deploy_review(
            &inv.pipelines[0].pipeline.id,
            &stages[0],
            &stages[1],
            items,
            &[],
            &picked,
        );
        assert!(review.risks().count() > 0);
        let lines = confirm_lines(&review);
        let rows = risk_rows(&review);
        for (_, risk) in review.risks() {
            assert!(rows.iter().any(|r| r[2] == risk.table));
        }
        let loud = lines.iter().filter(|l| l.tone != Severity::Info).count();
        assert!(loud >= rows.len(), "nothing is left out of the dialog");
    }
}
