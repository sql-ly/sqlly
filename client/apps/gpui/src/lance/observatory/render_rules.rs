//! The Rules tab: the rule-set editor, load/save of versioned JSON, and the
//! evaluation with its sampled uncertainty.

use super::rules::rule_draft_text;
use super::rules_model::status_counts;
use super::*;
use crate::lance::view_support::{DisabledWhy as _, reason};

impl ObservatoryView {
    fn render_rule_editor(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let (uses_value, uses_maximum, uses_label, uses_class) = self.rule_draft.kind.fields();
        let controls = &self.rule_controls;
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.observatory.rule_kind_label",
                Select::new(&controls.kind_select)
                    .w(px(Theme::scaled(240.0)))
                    .into_any_element(),
            ));
        if uses_class {
            row = row.child(field(
                "lance.observatory.rule_class_label",
                Select::new(&controls.class_select)
                    .w(px(Theme::scaled(200.0)))
                    .into_any_element(),
            ));
        }
        if uses_label {
            row = row.child(field(
                "lance.observatory.rule_label_label",
                Input::new(&controls.label_input)
                    .w(px(Theme::scaled(140.0)))
                    .into_any_element(),
            ));
        }
        if uses_value {
            row = row.child(field(
                "lance.observatory.rule_value_label",
                Input::new(&controls.value_input)
                    .w(px(Theme::scaled(110.0)))
                    .into_any_element(),
            ));
        }
        if uses_maximum {
            row = row.child(field(
                "lance.observatory.rule_maximum_label",
                Input::new(&controls.maximum_input)
                    .w(px(Theme::scaled(110.0)))
                    .into_any_element(),
            ));
        }
        row.child(field(
            "lance.observatory.rule_description_label",
            Input::new(&controls.description_input)
                .w(px(Theme::scaled(220.0)))
                .into_any_element(),
        ))
        .child(
            Button::new("observatory-add-rule")
                .primary()
                .label(crate::localization::text(
                    "lance.observatory.add_rule_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.add_rule(cx))),
        )
        .into_any_element()
    }

    pub(super) fn render_rules(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(note_text("lance.observatory.rules_editor_note"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        Button::new("observatory-export-report")
                            .disabled_why(
                                reason(
                                    self.run.is_none(),
                                    "lance.disabled_reason.observatory_needs_run",
                                )
                                .or_else(|| {
                                    reason(
                                        self.export_operation.is_active(),
                                        "lance.disabled_reason.busy",
                                    )
                                }),
                            )
                            .label(crate::localization::text(
                                "lance.observatory.export_report_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.export_report(cx))),
                    )
                    .child(
                        Button::new("observatory-export-rules")
                            .disabled_why(
                                reason(
                                    self.rule_editor.rules().is_empty(),
                                    "lance.disabled_reason.observatory_no_rules",
                                )
                                .or_else(|| {
                                    reason(
                                        self.export_operation.is_active(),
                                        "lance.disabled_reason.busy",
                                    )
                                }),
                            )
                            .label(crate::localization::text(
                                "lance.observatory.export_rules_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.save_rules(cx))),
                    )
                    .child(
                        Button::new("observatory-import-rules")
                            .disabled_why(reason(
                                self.rules_operation.is_active(),
                                "lance.disabled_reason.busy",
                            ))
                            .label(crate::localization::text(
                                "lance.observatory.import_rules_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.import_rules(cx))),
                    ),
            );
        if let Some(set) = &self.rule_editor.set {
            let key = if self.rule_editor.dirty {
                "lance.observatory.rule_set_unsaved"
            } else {
                "lance.observatory.rule_set_saved"
            };
            body = body.child(div().text_size(px(Theme::font_size_ratio(0.85))).child(
                crate::localization::format(
                    key,
                    &[
                        ("name", &set.name),
                        ("revision", &set.revision.to_string()),
                        ("count", &crate::localization::count(set.rules.len())),
                    ],
                ),
            ));
        }
        body = body.child(self.render_rule_editor(cx));
        if let Some(error) = self.rule_validation {
            body = body.child(warning_text(rule_draft_text(error)));
        }
        body = body
            .child(resizable_pane(
                "lance.observatory.rule_list_label",
                self.rule_list_grid.as_ref(),
                "lance.observatory.no_rule_list",
                170.0,
                cx,
            ))
            // In a row so the column layout doesn't stretch the button
            // across the pane.
            .child(
                div().flex().flex_row().child(
                    Button::new("observatory-remove-rule")
                        .disabled_why(reason(
                            self.rule_list_grid.is_none(),
                            "lance.disabled_reason.observatory_no_rules",
                        ))
                        .label(crate::localization::text(
                            "lance.observatory.remove_rule_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.remove_selected_rule(cx))),
                ),
            );
        if let Some(evaluation) = &self.evaluation {
            let counts = status_counts(evaluation)
                .iter()
                .map(|(status, count)| {
                    format!(
                        "{} {count}",
                        crate::localization::text(rule_status_key(*status))
                    )
                })
                .collect::<Vec<_>>()
                .join(" · ");
            body = body.child(div().text_size(px(Theme::font_size_ratio(0.85))).child(
                crate::localization::format(
                    "lance.observatory.evaluation_summary",
                    &[
                        ("revision", &evaluation.rule_set_revision.to_string()),
                        ("version", &evaluation.resolved_version.to_string()),
                        ("counts", &counts),
                    ],
                ),
            ));
            body = body.child(note_text("lance.observatory.inconclusive_note"));
        }
        // Without a profile the results pane itself says what to do; the
        // rule list above already invites adding or importing rules.
        body.child(resizable_pane(
            "lance.observatory.rules_label",
            self.rules_grid.as_ref(),
            if self.run.is_none() {
                "lance.observatory.rules_need_run"
            } else {
                "lance.observatory.no_rules"
            },
            250.0,
            cx,
        ))
        .into_any_element()
    }
}
