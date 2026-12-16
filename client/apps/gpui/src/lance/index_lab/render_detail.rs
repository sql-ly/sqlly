//! Index Autopsy evidence section: attempts, the parsed engine plan with
//! its raw text, missed records and the benchmark context.

use super::*;
use crate::lance::view_support::{DisabledWhy as _, reason};
use crate::lance::view_support::{beside_inputs, select_width};

impl IndexLabView {
    pub(super) fn render_evidence(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.report.is_none() {
            return self.render_empty("lance.index_lab.no_report");
        }
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_end()
                .gap(px(Theme::scaled(8.0)))
                .child(field(
                    "lance.index_lab.configuration_label",
                    Select::new(&self.configuration_select)
                        .w(select_width(
                            self.configuration_rows
                                .iter()
                                .map(|row| super::text::configuration_label(&row.id)),
                            170.0,
                            360.0,
                        ))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.index_lab.query_label",
                    Select::new(&self.query_select)
                        .w(px(Theme::scaled(170.0)))
                        .into_any_element(),
                ))
                .child(beside_inputs(
                    Button::new("index-lab-evidence-lookup")
                        .disabled_why(
                            reason(
                                self.selected_query.is_none(),
                                if self.query_rows.is_empty() {
                                    "lance.index_lab.no_queries"
                                } else {
                                    "lance.index_lab.select_query_reason"
                                },
                            )
                            .or_else(|| {
                                reason(
                                    self.records_operation.is_active(),
                                    "lance.index_lab.lookup_running_reason",
                                )
                            }),
                        )
                        .label(crate::localization::text(
                            "lance.index_lab.lookup_missed_evidence_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.look_up_missed(cx))),
                )),
        );
        let attempt_grid = self.attempt_grid.clone();
        body = body.child(resizable_pane(
            "lance.index_lab.attempts_label",
            attempt_grid.as_ref(),
            "lance.index_lab.no_attempts",
            Theme::scaled(170.0),
            cx,
        ));
        body = body.child(self.render_plan(cx));
        let query = self.report.as_ref().and_then(|report| {
            let configuration = self.selected_configuration.as_deref()?;
            let query = self.selected_query.as_deref()?;
            selected_query(report, configuration, query)
        });
        let missed = query
            .map(|query| query.missed_ids.join(", "))
            .unwrap_or_default();
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(12.0)))
                .text_size(px(Theme::font_size_ratio(0.85)))
                .child(crate::localization::format(
                    "lance.index_lab.missed_summary",
                    &[(
                        "count",
                        &query.map_or(0, |query| query.missed_ids.len()).to_string(),
                    )],
                ))
                .child(div().text_color(Theme::text_dim()).child(missed)),
        );
        let record_grid = self.record_grid.clone();
        body = body.child(resizable_pane(
            "lance.index_lab.records_label",
            record_grid.as_ref(),
            "lance.index_lab.no_records",
            Theme::scaled(170.0),
            cx,
        ));
        let context_grid = self.report.as_ref().map(|report| context_grid(report, cx));
        if let Some(grid) = context_grid {
            body = body.child(resizable_pane(
                "lance.index_lab.context_label",
                grid.as_ref(),
                "lance.index_lab.no_context",
                Theme::scaled(150.0),
                cx,
            ));
        }
        body.into_any_element()
    }

    /// The parsed operator tree beside the raw text it came from. Unknown
    /// operators are listed by name; facts the text does not show stay empty.
    fn render_plan(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut column = div().flex().flex_col().gap(px(Theme::scaled(4.0))).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(section_label("lance.index_lab.plan_label"))
                .child(
                    Button::new("index-lab-parse-plan")
                        .disabled_why(reason(
                            self.attempt_rows.iter().all(|row| row.raw_plan.is_none()),
                            "lance.disabled_reason.index_no_plan",
                        ))
                        .label(crate::localization::text(
                            "lance.index_lab.parse_plan_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.parse_plan(cx);
                            cx.notify();
                        })),
                ),
        );
        let Some(plan) = &self.parsed_plan else {
            return column
                .child(note_text("lance.index_lab.no_plan"))
                .into_any_element();
        };
        let facts = &plan.facts;
        let flag = |value: Option<bool>| match value {
            Some(true) => crate::localization::text("lance.index_lab.plan_fact_yes").to_string(),
            Some(false) => crate::localization::text("lance.index_lab.plan_fact_no").to_string(),
            None => crate::localization::text("lance.index_lab.plan_fact_not_shown").to_string(),
        };
        column = column.child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .child(crate::localization::format(
                    "lance.index_lab.plan_facts",
                    &[
                        ("ann", &flag(facts.vector_index_used)),
                        ("scalar", &flag(facts.scalar_index_used)),
                        (
                            "fragments",
                            &facts
                                .fragments_read
                                .map(|count| count.to_string())
                                .unwrap_or_else(|| flag(None)),
                        ),
                        ("filters", &crate::localization::count(facts.filters.len())),
                    ],
                )),
        );
        column = column.child(note(if plan.is_analyze {
            crate::localization::text("lance.index_lab.plan_kind_analyze").to_string()
        } else {
            crate::localization::text("lance.index_lab.plan_kind_explain").to_string()
        }));
        if !plan.unknown_operators.is_empty() {
            column = column.child(warning_text(crate::localization::format(
                "lance.index_lab.plan_unknown_operators",
                &[("operators", &plan.unknown_operators.join(", "))],
            )));
        }
        // The service's caveat is one fixed English sentence; word it from
        // the catalog so it follows the app language.
        column = column.child(note_text("lance.index_lab.plan_parse_note"));
        column = column.child(resizable_pane(
            "lance.index_lab.plan_tree_label",
            self.plan_grid.as_ref(),
            "lance.index_lab.no_plan_tree",
            170.0,
            cx,
        ));
        column
            .child(section_label("lance.index_lab.plan_raw_label"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .max_h(px(Theme::scaled(160.0)))
                    .overflow_y_scrollbar()
                    .font_family(Theme::editor_font_family())
                    .child(note(plan.raw.clone())),
            )
            .into_any_element()
    }

    pub(super) fn render_empty(&self, key: &'static str) -> AnyElement {
        empty_text(key)
    }
}
