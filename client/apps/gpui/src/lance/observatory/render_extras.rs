//! Projection choice, the sampled-statistics tab, the rerun key and the
//! batch-repair tab.

use crate::lance::view_support::beside_inputs;
use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui_component::checkbox::Checkbox;
use sqlly_services::embedding_lab::{
    AnomalyClass, BatchRepairPlan, ProjectionAvailability, ProjectionOutcome, RepairCaveat,
    RepairCoverage,
};

use super::rules::repair_draft_text;
use super::rules_model::{anomaly_class_key, rerun_key_json};
use super::*;

fn small(text: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .child(text)
        .into_any_element()
}

/// Why `algorithm` cannot run, as a cause that completes "Not available:".
/// The backend's reason is a whole English sentence that already says the
/// algorithm is not available, so known algorithms use catalog text.
pub(super) fn projection_unavailable_reason(
    algorithm: ProjectionAlgorithm,
    backend_reason: &str,
) -> String {
    match algorithm {
        ProjectionAlgorithm::Umap => {
            crate::localization::text("lance.observatory.umap_unavailable_reason").to_string()
        }
        ProjectionAlgorithm::Pca => backend_reason.to_owned(),
    }
}

/// A repair plan's caveats in the active language. Plans saved before the
/// caveats were structured keep their stored English lines.
fn repair_caveat_lines(plan: &BatchRepairPlan) -> Vec<String> {
    use crate::localization::{count, format, text};
    if plan.caveat_kinds.is_empty() {
        return plan.caveats.clone();
    }
    plan.caveat_kinds
        .iter()
        .map(|caveat| match caveat {
            RepairCaveat::PartialReviewQueue { listed, total } => format(
                "lance.observatory.repair_caveat_kind.partial_review_queue",
                &[("listed", count(listed)), ("total", count(total))],
            ),
            RepairCaveat::RowBudget { scanned_rows } => format(
                "lance.observatory.repair_caveat_kind.row_budget",
                &[("rows", count(scanned_rows))],
            ),
            RepairCaveat::UnusualClasses => {
                text("lance.observatory.repair_caveat_kind.unusual_classes")
            }
            RepairCaveat::DuplicateKeepsFirst => {
                text("lance.observatory.repair_caveat_kind.duplicate_keeps_first")
            }
        })
        .collect()
}

pub(super) fn projection_unavailable_text(
    algorithm: ProjectionAlgorithm,
    backend_reason: &str,
) -> String {
    crate::localization::format(
        "lance.observatory.projection_unavailable",
        &[(
            "reason",
            &projection_unavailable_reason(algorithm, backend_reason),
        )],
    )
}

impl ObservatoryView {
    /// PCA or UMAP. Unavailable algorithms stay listed but disabled, with
    /// the backend's reason beside them.
    pub(super) fn render_projection_choice(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(section_label("lance.observatory.projection_label"));
        for algorithm in ProjectionAlgorithm::ALL {
            let (key, id) = match algorithm {
                ProjectionAlgorithm::Pca => ("lance.observatory.projection_pca", "observatory-pca"),
                ProjectionAlgorithm::Umap => {
                    ("lance.observatory.projection_umap", "observatory-umap")
                }
            };
            let availability = algorithm.availability();
            let available = availability == ProjectionAvailability::Available;
            let selected = self.projection == algorithm;
            row = row.child(
                Checkbox::new(id)
                    .label(crate::localization::text(key))
                    .checked(selected)
                    .disabled(!available || self.form_disabled())
                    .on_click(cx.listener(move |this, _: &bool, _, cx| {
                        if this.projection != algorithm {
                            this.projection = algorithm;
                            this.invalidate_report();
                        }
                        cx.notify();
                    })),
            );
            if let ProjectionAvailability::Unavailable { reason } = availability {
                row = row.child(note(projection_unavailable_text(algorithm, &reason)));
            }
        }
        row.into_any_element()
    }

    pub(super) fn render_projection_outcome(&self) -> Option<AnyElement> {
        match &self.run.as_ref()?.projection {
            ProjectionOutcome::Projected { .. } => None,
            ProjectionOutcome::TooFewSamples { sample_size, .. } => {
                Some(warning_text(crate::localization::format(
                    "lance.observatory.projection_too_few",
                    &[("count", &crate::localization::count(sample_size))],
                )))
            }
            ProjectionOutcome::Unavailable { algorithm, reason } => {
                Some(warning_text(crate::localization::format(
                    "lance.observatory.projection_fell_back",
                    &[("reason", &projection_unavailable_reason(*algorithm, reason))],
                )))
            }
        }
    }

    /// The inputs that fully determine the run: rerunning them against the
    /// same version gives the same report.
    pub(super) fn render_rerun_key(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let run = self.run.as_ref()?;
        let key = &run.rerun_key;
        Some(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                // Wraps in a narrow window instead of running past the
                // panel's edge.
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(small(crate::localization::format(
                            "lance.observatory.rerun_key_summary",
                            &[
                                ("version", &key.resolved_version.to_string()),
                                ("seed", &key.request.seed.to_string()),
                                ("rows", &crate::localization::count(key.request.row_budget)),
                                (
                                    "sample",
                                    &crate::localization::count(key.request.sample_budget),
                                ),
                            ],
                        ))),
                )
                .child(
                    Button::new("observatory-copy-rerun-key")
                        .tooltip(rerun_key_json(key))
                        .label(crate::localization::text(
                            "lance.observatory.copy_rerun_key_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.copy_rerun_key(cx))),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_sample(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        let Some(run) = self.run.clone() else {
            return body
                .child(empty_text("lance.observatory.no_sample_report"))
                .into_any_element();
        };
        body = body.children(self.render_rerun_key(cx));
        body = body.child(section_label("lance.observatory.components_label"));
        match &run.components {
            Some(components) => {
                body = body.child(warning_text(crate::localization::format(
                    "lance.observatory.components_sample",
                    &[
                        (
                            "sample",
                            &crate::localization::count(components.sample_size),
                        ),
                        ("seed", &components.seed.to_string()),
                        ("dimensions", &components.dimensions.to_string()),
                    ],
                )));
                // The service's caveat is one English sentence about the
                // sample size; word it from the catalog instead.
                if !components.caveat.is_empty() {
                    body = body.child(note(crate::localization::format(
                        "lance.observatory.components_caveat",
                        &[("count", &crate::localization::count(components.sample_size))],
                    )));
                }
                if !components.constant_component_indices.is_empty() {
                    body = body.child(small(crate::localization::format(
                        "lance.observatory.constant_components",
                        &[(
                            "indices",
                            &components
                                .constant_component_indices
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(", "),
                        )],
                    )));
                }
                body = body.child(resizable_pane(
                    "lance.observatory.components_grid_label",
                    self.component_grid.as_ref(),
                    "lance.observatory.no_components",
                    220.0,
                    cx,
                ));
            }
            None => body = body.child(note_text("lance.observatory.no_components_note")),
        }
        body = body.child(section_label("lance.observatory.density_label"));
        match &run.density {
            Some(density) => {
                let value = |v: Option<f64>| {
                    v.map(|v| crate::localization::decimal(v, 4))
                        .unwrap_or_default()
                };
                body = body.child(warning_text(crate::localization::format(
                    "lance.observatory.density_sample",
                    &[
                        ("sample", &crate::localization::count(density.sample_size)),
                        ("k", &density.k.to_string()),
                        ("metric", &format!("{:?}", density.metric)),
                    ],
                )));
                body = body.child(small(crate::localization::format(
                    "lance.observatory.density_summary",
                    &[
                        ("p10", &value(density.nearest_p10)),
                        ("p50", &value(density.nearest_p50)),
                        ("p90", &value(density.nearest_p90)),
                        ("mean_k", &value(density.mean_k_p50)),
                        (
                            "zero",
                            &crate::localization::count(density.zero_distance_points),
                        ),
                    ],
                )));
                if !density.caveat.is_empty() {
                    body = body.child(note(crate::localization::format(
                        "lance.observatory.density_caveat",
                        &[("count", &crate::localization::count(density.sample_size))],
                    )));
                }
                body = body.child(resizable_pane(
                    "lance.observatory.density_grid_label",
                    self.density_grid.as_ref(),
                    "lance.observatory.no_density",
                    220.0,
                    cx,
                ));
            }
            None => body = body.child(note_text("lance.observatory.no_density_note")),
        }
        body.into_any_element()
    }

    pub(super) fn render_repair(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(note_text("lance.observatory.repair_note"));
        if self.run.is_none() {
            return body
                .child(empty_text("lance.observatory.no_repair_report"))
                .into_any_element();
        }
        let busy = self.repair_operation.is_active();
        let mut classes = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(Theme::scaled(10.0)));
        for class in AnomalyClass::ALL {
            let selected = self.repair_draft.classes.contains(&class);
            classes = classes.child(
                Checkbox::new(("observatory-repair-class", class as usize))
                    .label(crate::localization::text(anomaly_class_key(class)))
                    .checked(selected)
                    .disabled(busy)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        this.toggle_repair_class(class, *checked, cx)
                    })),
            );
        }
        body = body
            .child(section_label("lance.observatory.repair_classes_label"))
            .child(classes)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.observatory.repair_max_ids_label",
                        Input::new(&self.rule_controls.repair_max_input)
                            .w(px(Theme::scaled(110.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("observatory-plan-repair")
                            .primary()
                            .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                            .label(crate::localization::text(
                                "lance.observatory.plan_repair_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.plan_repair(cx))),
                    ))
                    .child(beside_inputs(
                        Button::new("observatory-preview-repair")
                            .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(
                                || {
                                    reason(
                                        !self.repair.can_preview(),
                                        "lance.disabled_reason.observatory_needs_plan",
                                    )
                                },
                            ))
                            .label(crate::localization::text(
                                "lance.observatory.preview_repair_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.preview_repair(cx))),
                    )),
            );
        if let Some(error) = self.repair_validation {
            body = body.child(warning_text(repair_draft_text(error)));
        }
        let Some(plan) = self.repair.plan.clone() else {
            return body.into_any_element();
        };
        let coverage = match &plan.coverage {
            RepairCoverage::CompleteTable => {
                crate::localization::text("lance.observatory.coverage_complete").to_string()
            }
            RepairCoverage::ScannedRowsOnly { scanned_rows } => crate::localization::format(
                "lance.observatory.coverage_scanned",
                &[("rows", &crate::localization::count(scanned_rows))],
            ),
            RepairCoverage::PartialReviewQueue { listed, total } => crate::localization::format(
                "lance.observatory.coverage_partial",
                &[
                    ("listed", &crate::localization::count(listed)),
                    ("total", &crate::localization::count(total)),
                ],
            ),
        };
        body = body.child(small(coverage));
        body = body.child(small(crate::localization::format(
            "lance.observatory.repair_plan_summary",
            &[
                ("listed", &crate::localization::count(plan.listed_ids)),
                ("version", &plan.resolved_version.to_string()),
            ],
        )));
        for caveat in repair_caveat_lines(&plan) {
            body = body.child(note(caveat));
        }
        match (&plan.predicate, &self.repair.preview) {
            (None, _) => {
                body = body.child(note_text("lance.observatory.repair_no_predicate"));
            }
            (Some(_), None) => {
                body = body.child(note_text("lance.observatory.repair_preview_first"));
            }
            (Some(predicate), Some(preview)) => {
                body = body.child(small(crate::localization::format(
                    "lance.observatory.repair_preview_count",
                    &[
                        ("matched", &crate::localization::count(preview.matched_rows)),
                        ("listed", &crate::localization::count(preview.listed_ids)),
                        ("version", &preview.version.to_string()),
                    ],
                )));
                if preview.id_column_not_unique {
                    body = body.child(warning_text(crate::localization::text(
                        "lance.observatory.repair_id_not_unique",
                    )));
                }
                body = body.child(note(crate::localization::format(
                    "lance.observatory.predicate_note",
                    &[("predicate", predicate)],
                )));
            }
        }
        let approved = self.repair.approved_predicate().is_some();
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Button::new("observatory-copy-predicate")
                        .disabled_why(reason(
                            !approved,
                            "lance.disabled_reason.observatory_needs_approval",
                        ))
                        .label(crate::localization::text(
                            "lance.observatory.copy_predicate_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.copy_predicate(cx))),
                )
                .child(
                    Button::new("observatory-open-management")
                        .disabled_why(reason(
                            !approved,
                            "lance.disabled_reason.observatory_needs_approval",
                        ))
                        .label(crate::localization::text(
                            "lance.observatory.open_management_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.request_repair(cx))),
                ),
        );
        body.child(resizable_pane(
            "lance.observatory.review_queue_label",
            self.review_grid.as_ref(),
            "lance.observatory.no_review_queue",
            200.0,
            cx,
        ))
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_umap_note_says_not_available_once() {
        let ProjectionAvailability::Unavailable { reason } =
            ProjectionAlgorithm::Umap.availability()
        else {
            panic!("UMAP is expected to be unavailable");
        };
        let text = projection_unavailable_text(ProjectionAlgorithm::Umap, &reason);
        // The catalog's prefix ("Not available: ") appears once, followed by
        // the localized cause, never by the backend's whole sentence.
        let prefix = crate::localization::format(
            "lance.observatory.projection_unavailable",
            &[("reason", "")],
        );
        let prefix = prefix.trim();
        assert!(!prefix.is_empty() && !prefix.starts_with("lance."));
        assert_eq!(text.matches(prefix).count(), 1, "{text}");
        assert!(!text.contains(&reason), "{text}");
        assert!(text.contains(&crate::localization::text(
            "lance.observatory.umap_unavailable_reason"
        )));
        // The "did not run" warning carries the same cause.
        assert_eq!(
            projection_unavailable_reason(ProjectionAlgorithm::Umap, &reason),
            crate::localization::text("lance.observatory.umap_unavailable_reason")
        );
    }
}
