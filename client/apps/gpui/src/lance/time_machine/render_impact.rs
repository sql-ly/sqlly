//! Search impact section: side-by-side search controls, rank movement grid, correlation with
//! diffed records, and the after-restore verification step.

use crate::lance::view_support::natural_width;
use crate::lance::view_support::{DisabledWhy as _, reason};
use sqlly_lance::history::{
    HistoryChange, RankMovementKind, RestoreSearchVerdict, SearchChangeCorrelation,
    SearchResultDiff,
};

use super::grids::optional_text;
use super::impact_model::CorrelationUnavailable;
use super::*;

impl LanceTimeMachineView {
    pub(super) fn render_impact(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.restore_commit_operation.is_active();
        let running = self.impact.operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(section_label("lance.time_machine.impact_title"))
            .child(note_text("lance.time_machine.impact_explainer"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.time_machine.impact_vector_column_label",
                        Select::new(&self.impact.vector_select)
                            .w(px(Theme::scaled(180.0)))
                            .disabled(busy || running)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.time_machine.impact_id_column_label",
                        Select::new(&self.impact.id_select)
                            .w(px(Theme::scaled(160.0)))
                            .disabled(busy || running)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.time_machine.impact_query_record_label",
                        div()
                            .w(px(Theme::scaled(180.0)))
                            .child(Input::new(&self.impact.query_input).disabled(busy || running))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.time_machine.impact_k_label",
                        div()
                            .w(px(Theme::scaled(70.0)))
                            .child(Input::new(&self.impact.k_input).disabled(busy || running))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(if running {
                        Button::new("lance-cancel-impact-search")
                            .disabled_why(reason(
                                self.impact.operation.phase() == OperationPhase::CancelRequested,
                                "lance.disabled_reason.cancelling",
                            ))
                            .label(crate::localization::text(
                                "lance.time_machine.impact_cancel_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.impact.operation.cancel();
                                cx.notify();
                            }))
                    } else {
                        Button::new("lance-run-impact-search")
                            .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(
                                || {
                                    reason(
                                        self.model.versions().len() <= 1,
                                        "lance.disabled_reason.time_needs_history",
                                    )
                                },
                            ))
                            .label(crate::localization::text(
                                "lance.time_machine.impact_run_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.run_impact_search(cx)))
                    })),
            );
        if let Some(validation) = &self.impact.validation {
            body = body.child(warning_text(crate::localization::text(
                validation.message_key(),
            )));
        }
        if running {
            body = body.child(note_text("lance.time_machine.impact_running"));
        }
        if let Some(error) = &self.impact.error {
            body = body.child(error_text(time_machine_error_message(error)));
        }
        if let Some(impact) = &self.impact.impact {
            body = body
                .child(note(crate::localization::format(
                    "lance.time_machine.impact_query_summary",
                    &[
                        (
                            "record_id",
                            impact.query_record.as_deref().unwrap_or_default(),
                        ),
                        ("base_version", &impact.diff.base_version.to_string()),
                        ("target_version", &impact.diff.target_version.to_string()),
                        ("k", &impact.run.k.to_string()),
                        ("dimension", &impact.run.query_dimension.to_string()),
                    ],
                )))
                .child(movement_summary(&impact.diff))
                .child(correlation_element(&impact.correlation))
                .child(sized_grid_pane(
                    "lance.time_machine.impact_grid_label",
                    self.impact.movement_grid.as_ref(),
                    "lance.time_machine.impact_no_hits",
                    COMPARISON_GRID_MAX,
                    cx,
                ));
        }
        body.child(self.render_verification(cx)).into_any_element()
    }

    fn render_verification(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(plan) = self.impact.verification_plan else {
            return div().into_any_element();
        };
        let running = self.impact.verify_operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(5.0)))
            .pt(px(Theme::scaled(6.0)))
            .child(section_label("lance.time_machine.verify_title"))
            .child(note(crate::localization::format(
                "lance.time_machine.verify_explainer",
                &[
                    ("pre_restore_version", &plan.pre_restore_head.to_string()),
                    ("restored_version", &plan.restored_version.to_string()),
                    ("new_version", &plan.new_head.to_string()),
                ],
            )))
            .child(natural_width(if running {
                Button::new("lance-cancel-verify-restore")
                    .disabled_why(reason(
                        self.impact.verify_operation.phase() == OperationPhase::CancelRequested,
                        "lance.disabled_reason.cancelling",
                    ))
                    .label(crate::localization::text(
                        "lance.time_machine.verify_cancel_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.impact.verify_operation.cancel();
                        cx.notify();
                    }))
            } else {
                Button::new("lance-verify-restore")
                    .primary()
                    .label(crate::localization::text(
                        "lance.time_machine.verify_run_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.run_restore_verification(cx)))
            }));
        if running {
            body = body.child(note_text("lance.time_machine.verify_running"));
        }
        if let Some(error) = &self.impact.verify_error {
            body = body.child(error_text(time_machine_error_message(error)));
        }
        if let Some(verification) = &self.impact.verification {
            body = body
                .child(match verification.verdict {
                    RestoreSearchVerdict::MatchesRestoredVersion => div()
                        .text_color(Theme::success())
                        .child(crate::localization::format(
                            "lance.time_machine.verify_matches",
                            &[("restored_version", &plan.restored_version.to_string())],
                        ))
                        .into_any_element(),
                    RestoreSearchVerdict::DiffersFromRestoredVersion => {
                        warning_text(crate::localization::format(
                            "lance.time_machine.verify_differs",
                            &[
                                ("restored_version", &plan.restored_version.to_string()),
                                (
                                    "changed_count",
                                    &result_change_count(&verification.against_restored)
                                        .to_string(),
                                ),
                            ],
                        ))
                    }
                })
                .child(movement_summary(&verification.before_after))
                .child(sized_grid_pane(
                    "lance.time_machine.verify_grid_label",
                    self.impact.verification_grid.as_ref(),
                    "lance.time_machine.verify_no_hits",
                    COMPARISON_GRID_MAX,
                    cx,
                ));
        }
        body.into_any_element()
    }
}

fn result_change_count(diff: &SearchResultDiff) -> usize {
    diff.movements
        .iter()
        .filter(|movement| movement.kind() != RankMovementKind::Unchanged)
        .count()
}

fn movement_summary(diff: &SearchResultDiff) -> AnyElement {
    let overlap = diff.overlap_ratio().map_or_else(
        || crate::localization::text("lance.time_machine.impact_overlap_unavailable"),
        |ratio| format!("{:.0}%", ratio * 100.0),
    );
    note(crate::localization::format(
        "lance.time_machine.impact_movement_summary",
        &[
            ("base_version", &diff.base_version.to_string()),
            ("target_version", &diff.target_version.to_string()),
            ("shared_count", &crate::localization::count(diff.shared)),
            ("overlap", &overlap),
            (
                "entered_count",
                &diff.count(RankMovementKind::Entered).to_string(),
            ),
            (
                "dropped_count",
                &diff.count(RankMovementKind::Dropped).to_string(),
            ),
            (
                "moved_count",
                &(diff.count(RankMovementKind::MovedUp) + diff.count(RankMovementKind::MovedDown))
                    .to_string(),
            ),
        ],
    ))
}

fn correlation_element(
    correlation: &Result<SearchChangeCorrelation, CorrelationUnavailable>,
) -> AnyElement {
    let correlation = match correlation {
        Ok(correlation) => correlation,
        Err(reason) => return note_text(reason.message_key()),
    };
    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(2.0)))
        .child(note(crate::localization::format(
            "lance.time_machine.correlation_summary",
            &[
                (
                    "overlap_count",
                    &crate::localization::count(correlation.overlapping.len()),
                ),
                (
                    "result_change_count",
                    &correlation.result_changes.to_string(),
                ),
                (
                    "diffed_count",
                    &crate::localization::count(correlation.diffed_records),
                ),
            ],
        )))
        .child(warning_text(crate::localization::text(
            "lance.time_machine.correlation_not_proof",
        )));
    if !correlation.record_diff_complete {
        body = body.child(warning_text(crate::localization::text(
            "lance.time_machine.correlation_diff_incomplete",
        )));
    }
    body.into_any_element()
}

fn movement_text(kind: RankMovementKind) -> String {
    crate::localization::text(match kind {
        RankMovementKind::Entered => "lance.time_machine.movement_entered",
        RankMovementKind::Dropped => "lance.time_machine.movement_dropped",
        RankMovementKind::MovedUp => "lance.time_machine.movement_up",
        RankMovementKind::MovedDown => "lance.time_machine.movement_down",
        RankMovementKind::Unchanged => "lance.time_machine.movement_unchanged",
    })
}

fn record_change_text(
    id: &str,
    correlation: &Result<SearchChangeCorrelation, CorrelationUnavailable>,
) -> String {
    let Ok(correlation) = correlation else {
        return crate::localization::text("lance.time_machine.record_change_unavailable");
    };
    let change = correlation
        .overlapping
        .iter()
        .find(|item| item.movement.id == id)
        .map(|item| item.record_change);
    crate::localization::text(match change {
        Some(HistoryChange::Added) => "lance.time_machine.record_change_added",
        Some(HistoryChange::Removed) => "lance.time_machine.record_change_removed",
        Some(HistoryChange::Changed) => "lance.time_machine.record_change_changed",
        Some(HistoryChange::Unchanged) | None if correlation.record_diff_complete => {
            "lance.time_machine.record_change_none"
        }
        Some(HistoryChange::Unchanged) | None => "lance.time_machine.record_change_not_examined",
    })
}

fn optional_number(value: Option<impl ToString>) -> CellValue {
    optional_text(value.map(|value| value.to_string()).as_deref())
}

/// Rank movements between two hit lists. With a correlation, a column shows each record's
/// change in the record diff; without one (restore verification) that column is omitted.
pub(super) fn movement_grid(
    diff: &SearchResultDiff,
    correlation: Option<&Result<SearchChangeCorrelation, CorrelationUnavailable>>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if diff.movements.is_empty() {
        return None;
    }
    let mut columns = vec![
        text_column(
            &crate::localization::text("lance.time_machine.impact_id_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.time_machine.impact_movement_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::format(
                "lance.time_machine.impact_base_rank_column",
                &[("version", &diff.base_version.to_string())],
            ),
            "Utf8",
        ),
        text_column(
            &crate::localization::format(
                "lance.time_machine.impact_target_rank_column",
                &[("version", &diff.target_version.to_string())],
            ),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.time_machine.impact_delta_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::format(
                "lance.time_machine.impact_base_distance_column",
                &[("version", &diff.base_version.to_string())],
            ),
            "Utf8",
        ),
        text_column(
            &crate::localization::format(
                "lance.time_machine.impact_target_distance_column",
                &[("version", &diff.target_version.to_string())],
            ),
            "Utf8",
        ),
    ];
    if correlation.is_some() {
        columns.push(text_column(
            &crate::localization::text("lance.time_machine.impact_record_change_column"),
            "Utf8",
        ));
    }
    let rows = diff
        .movements
        .iter()
        .map(|movement| {
            let mut row = vec![
                CellValue::String(movement.id.clone()),
                CellValue::String(movement_text(movement.kind())),
                optional_number(movement.base_rank),
                optional_number(movement.target_rank),
                optional_number(movement.rank_delta().map(|delta| format!("{delta:+}"))),
                optional_number(movement.base_distance),
                optional_number(movement.target_distance),
            ];
            if let Some(correlation) = correlation {
                row.push(CellValue::String(record_change_text(
                    &movement.id,
                    correlation,
                )));
            }
            row
        })
        .collect();
    metadata_grid(columns, rows, cx)
}
