//! Time Machine header, version controls, comparison and error panel.

use super::*;
use crate::lance::view_support::{
    DisabledWhy as _, disclosure_toggle_text, natural_width, reason, sub_tab_bar, text_line_box,
};

impl LanceTimeMachineView {
    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirmation_reset_pending {
            self.confirmation_reset_pending = false;
            self.confirmation_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            self.model.confirm_restore("");
        }
        if !self.selects_dirty {
            return;
        }
        self.syncing_selects = true;
        let version_labels = self
            .model
            .versions()
            .iter()
            .map(|version| version.to_string())
            .collect::<Vec<_>>();
        let base_index = self
            .model
            .base_version
            .and_then(|selected| {
                self.model
                    .versions()
                    .iter()
                    .position(|version| *version == selected)
            })
            .map(IndexPath::new);
        let target_index = self
            .model
            .target_version
            .and_then(|selected| {
                self.model
                    .versions()
                    .iter()
                    .position(|version| *version == selected)
            })
            .map(IndexPath::new);
        self.base_select.update(cx, |select, cx| {
            select.set_items(version_labels.clone(), window, cx);
            select.set_selected_index(base_index, window, cx);
        });
        self.target_select.update(cx, |select, cx| {
            select.set_items(version_labels, window, cx);
            select.set_selected_index(target_index, window, cx);
        });
        let key_labels = self
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect::<Vec<_>>();
        let key_index = self
            .model
            .key_column
            .as_ref()
            .and_then(|selected| {
                self.columns
                    .iter()
                    .position(|column| &column.name == selected)
            })
            .map(IndexPath::new);
        self.key_select.update(cx, |select, cx| {
            select.set_items(key_labels, window, cx);
            select.set_selected_index(key_index, window, cx);
        });
        self.syncing_selects = false;
        self.selects_dirty = false;
    }

    pub(super) fn render_header(&mut self, tabs: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let permission = self.model.restore.permission();
        let offer_settings = !permission.profile_write_opt_in && !self.profile.is_lance_remote();
        // Only a reason restore is impossible gets a line (in warning
        // colour, so the restore controls explain themselves); otherwise the
        // checkbox alone shows whether restore is allowed. A read-only
        // connection is already said once for this panel, by the note on
        // the Change tabs above it (with the reason on hover), so the panel
        // keeps only its way out: the connection safety button.
        let blocked_reason = if !permission.profile_write_opt_in {
            crate::lance::model::LanceAccessChip::for_tab(&self.profile, None, None)
                .allows_writes()
                .then(|| crate::localization::text("lance.time_machine.profile_read_only"))
        } else if permission.runtime_read_only {
            Some(crate::localization::text(
                "lance.time_machine.runtime_read_only",
            ))
        } else {
            permission.historical_checkout.map(|version| {
                crate::localization::format(
                    "lance.time_machine.historical_read_only",
                    &[("version", &version.to_string())],
                )
            })
        };
        // The reason and the buttons centre on one line while they fit;
        // wrapped (760 points) they keep only their own height.
        let beside_title = |child: AnyElement| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .self_center()
                .child(child)
        };
        let reason_line = {
            let line = text_line_box(Theme::font_size_ratio(0.85));
            (line / 2.0).ceil() * 2.0
        };
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_start()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .flex_shrink_0()
            .border_b_1()
            .border_color(Theme::border())
            .children(blocked_reason.map(|reason| {
                beside_title(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::warning())
                        .child(reason)
                        .into_any_element(),
                )
                .min_h(px(reason_line))
            }))
            // A cloud connection has no write setting to open.
            .when(offer_settings, |element| {
                element.child(beside_title(
                    Button::new("lance-time-request-write-opt-in")
                        .label(crate::localization::text(
                            "lance.time_machine.open_connection_safety_button",
                        ))
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(LanceTimeMachineEvent::WriteOptInRequested);
                        }))
                        .into_any_element(),
                ))
            })
            .when(permission.context_allows_writes(), |element| {
                element.child(beside_title(
                    Checkbox::new("lance-time-enable-writes")
                        .label(crate::localization::text(
                            "lance.time_machine.enable_writes_checkbox",
                        ))
                        .checked(self.model.restore.panel_write_enabled())
                        .disabled(self.restore_commit_operation.is_active())
                        .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                            this.model.restore.set_panel_write_enabled(*enabled);
                            this.invalidate_restore(cx);
                        }))
                        .into_any_element(),
                ))
            })
            .child(beside_title(
                Button::new("lance-time-open-management")
                    .label(crate::localization::text(
                        "lance.time_machine.open_management_button",
                    ))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(LanceTimeMachineEvent::ManagementRequested);
                    }))
                    .into_any_element(),
            ))
            // The sub-tabs stand in for the tool's name; the breadcrumb
            // above names the connection and table.
            .map(|controls| crate::lance::view_support::tabbed_header(tabs, controls))
    }

    pub(super) fn render_version_controls(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.restore_commit_operation.is_active();
        let no_history = self.model.versions().len() <= 1;
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .flex_shrink_0()
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.time_machine.base_version_label",
                        Select::new(&self.base_select)
                            .w(px(Theme::scaled(160.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.time_machine.target_version_label",
                        Select::new(&self.target_select)
                            .w(px(Theme::scaled(160.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.time_machine.key_column_label",
                        Select::new(&self.key_select)
                            .w(px(Theme::scaled(200.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(beside_inputs(if self.compare_operation.is_active() {
                        Button::new("lance-cancel-compare")
                            .disabled_why(reason(
                                self.compare_operation.phase() == OperationPhase::CancelRequested,
                                "lance.disabled_reason.cancelling",
                            ))
                            .label(crate::localization::text(
                                "lance.time_machine.cancel_compare_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.compare_operation.cancel();
                                cx.notify();
                            }))
                    } else {
                        // Compare leads only on Diff: on Restore the main
                        // action is Rehearse / Restore once, and after a
                        // restore the Verify button leads.
                        let leads =
                            self.tab == TimeMachineTab::Diff && !self.comparison_predates_restore;
                        Button::new("lance-run-compare")
                            .when(leads, |button| button.primary())
                            .disabled_why(
                                reason(busy, "lance.disabled_reason.busy")
                                    .or_else(|| {
                                        reason(
                                            no_history,
                                            "lance.disabled_reason.time_needs_history",
                                        )
                                    })
                                    .or_else(|| {
                                        reason(
                                            self.columns.is_empty(),
                                            "lance.disabled_reason.time_needs_columns",
                                        )
                                    }),
                            )
                            .label(crate::localization::text(
                                "lance.time_machine.compare_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.compare(cx)))
                    }))
                    .child(beside_inputs(
                        Button::new("lance-refresh-time-history")
                            .disabled_why(reason(
                                busy || self.versions_operation.is_active(),
                                "lance.disabled_reason.busy",
                            ))
                            .label(crate::localization::text(
                                "lance.time_machine.refresh_versions_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.load_versions(cx))),
                    )),
            )
            .child(self.render_scope_controls(cx))
            .when(
                no_history && !self.versions_operation.is_active(),
                |element| element.child(note_text("lance.time_machine.no_earlier_versions")),
            )
            .when(self.versions_operation.is_active(), |element| {
                element.child(note_text("lance.time_machine.versions_loading"))
            })
            .when(self.schema_operation.is_active(), |element| {
                element.child(note_text("lance.time_machine.schema_loading"))
            })
            .when(self.compare_operation.is_active(), |element| {
                element.child(note_text(
                    if self.compare_operation.phase() == OperationPhase::CancelRequested {
                        "lance.time_machine.compare_cancelling"
                    } else {
                        "lance.time_machine.compare_loading"
                    },
                ))
            })
            // The version list and schema feed every tab under the pickers,
            // so their failures show here rather than on Diff alone.
            .children(
                self.versions_error
                    .as_ref()
                    .map(|error| self.render_error(error, RetryAction::Versions, cx)),
            )
            .children(
                self.schema_error
                    .as_ref()
                    .map(|error| self.render_error(error, RetryAction::Schema, cx)),
            )
            .into_any_element()
    }

    /// The inner tab row: Diff / Restore / Search impact / References.
    pub(super) fn render_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        sub_tab_bar(
            "lance-time-machine-tabs",
            TimeMachineTab::ALL
                .into_iter()
                .map(|tab| crate::localization::text(tab.label_key())),
            self.tab.index(),
            move |index, _, app| {
                this.update(app, |this, cx| {
                    this.show_tab(*index, cx);
                });
            },
        )
        .into_any_element()
    }

    /// The Restore tab: the rehearsal and commit once a comparison has run.
    pub(super) fn render_restore_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        if self.comparison.is_some() {
            body.child(self.render_restore(cx)).into_any_element()
        } else {
            body.child(empty_text("lance.time_machine.comparison_empty"))
                .into_any_element()
        }
    }

    pub(super) fn render_comparison(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        if let Some(error) = &self.compare_error {
            body = body.child(self.render_error(error, RetryAction::Compare, cx));
        }
        let Some(comparison) = self.comparison.as_ref() else {
            if !self.compare_operation.is_active()
                && self.versions_error.is_none()
                && self.schema_error.is_none()
                && self.compare_error.is_none()
            {
                body = body.child(empty_text("lance.time_machine.comparison_empty"));
            }
            return body.into_any_element();
        };
        let heavy = comparison.cost.cells_examined >= 1_000_000;
        let complete = matches!(comparison.completeness, ComparisonCompleteness::Complete);
        if self.comparison_predates_restore {
            // The result on screen describes the table before the restore:
            // the next step (Verify, with the pickers already set for it)
            // leads, and the old result folds away until asked for.
            let busy = self.compare_operation.is_active() || self.columns.is_empty();
            let verify = self.model.base_version.zip(self.model.target_version).map(
                |(restored, new_version)| {
                    natural_width(
                        Button::new("lance-time-verify-restore-diff")
                            .primary()
                            .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                            .label(super::render_restore::verify_restore_label(
                                restored,
                                new_version,
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                    )
                },
            );
            let open = self.stale_comparison_open;
            body = body.children(verify).child(disclosure_toggle_text(
                "lance-time-stale-comparison-toggle",
                crate::localization::format(
                    "lance.time_machine.comparison_before_restore",
                    &[
                        ("base_version", comparison.base_version.to_string()),
                        ("target_version", comparison.target_version.to_string()),
                    ],
                ),
                open,
                cx.listener(|this, _, _, cx| {
                    this.stale_comparison_open = !this.stale_comparison_open;
                    cx.notify();
                }),
            ));
            if !open {
                return body.into_any_element();
            }
        }
        body = body
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(3.0)))
                    .child(crate::localization::format(
                        "lance.time_machine.diff_summary",
                        &[
                            (
                                "added_count",
                                &crate::localization::count(comparison.counts.added),
                            ),
                            (
                                "removed_count",
                                &crate::localization::count(comparison.counts.removed),
                            ),
                            (
                                "changed_count",
                                &crate::localization::count(comparison.counts.changed),
                            ),
                            (
                                "unchanged_count",
                                &crate::localization::count(comparison.counts.unchanged),
                            ),
                        ],
                    ))
                    .child(if heavy {
                        warning_text(crate::localization::format(
                            "lance.time_machine.comparison_cost_warning",
                            &[
                                (
                                    "row_count",
                                    &crate::localization::count(comparison.cost.rows_examined),
                                ),
                                (
                                    "cell_count",
                                    &crate::localization::count(comparison.cost.cells_examined),
                                ),
                            ],
                        ))
                    } else {
                        let cost = crate::localization::format(
                            "lance.time_machine.comparison_cost",
                            &[
                                (
                                    "row_count",
                                    &crate::localization::count(comparison.cost.rows_examined),
                                ),
                                (
                                    "cell_count",
                                    &crate::localization::count(comparison.cost.cells_examined),
                                ),
                            ],
                        );
                        // A complete, cheap comparison is one caption line.
                        note(if complete {
                            format!(
                                "{cost} {}",
                                crate::localization::text("lance.time_machine.comparison_complete")
                            )
                        } else {
                            cost
                        })
                    }),
            )
            .when(heavy || !complete, |body| {
                body.child(completeness_element(comparison))
            });
        if comparison.cost.display_rows_truncated || comparison.rows.len() > DIFF_DISPLAY_ROW_LIMIT
        {
            body = body.child(warning_text(crate::localization::format(
                "lance.time_machine.display_truncated_warning",
                &[("display_limit", &DIFF_DISPLAY_ROW_LIMIT.to_string())],
            )));
        }
        let unchanged_columns = comparison
            .schema
            .iter()
            .filter(|row| row.kind == SchemaChangeKind::Unchanged)
            .count();
        body = body
            .when(unchanged_columns > 0, |element| {
                element.child(
                    Checkbox::new("lance-time-show-unchanged-columns")
                        .label(crate::localization::format(
                            "lance.time_machine.show_unchanged_columns",
                            &[("count", crate::localization::count(unchanged_columns))],
                        ))
                        .checked(self.show_unchanged_schema)
                        .on_click(cx.listener(|this, show: &bool, _window, cx| {
                            this.show_unchanged_schema = *show;
                            this.schema_grid = this.comparison.as_ref().and_then(|comparison| {
                                comparison_schema_grid(comparison, *show, cx)
                            });
                            cx.notify();
                        })),
                )
            })
            .child(sized_grid_pane(
                "lance.time_machine.schema_diff_label",
                self.schema_grid.as_ref(),
                "lance.time_machine.schema_unchanged",
                COMPARISON_GRID_MAX,
                cx,
            ))
            .child(sized_grid_pane(
                "lance.time_machine.row_diff_label",
                self.row_grid.as_ref(),
                "lance.time_machine.rows_unchanged",
                COMPARISON_GRID_MAX,
                cx,
            ));
        body.into_any_element()
    }

    pub(super) fn render_error(
        &self,
        error: &ManagementError,
        retry: RetryAction,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let unknown = matches!(error, ManagementError::OutcomeUnknown { .. });
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(5.0)))
            .child(error_text(time_machine_error_message(error)))
            .child(note(crate::localization::text(if unknown {
                "lance.time_machine.outcome_unknown_next_step"
            } else {
                "lance.time_machine.error_next_step"
            })))
            .when(
                !unknown && !matches!(error, ManagementError::Cancelled),
                |element| {
                    element.child(natural_width(
                        Button::new(("lance-time-retry", retry.index()))
                            .label(crate::localization::text(retry.label_key()))
                            .on_click(cx.listener(move |this, _, _, cx| match retry {
                                RetryAction::Versions => this.load_versions(cx),
                                RetryAction::Schema => this.load_schema(cx),
                                RetryAction::Compare => this.compare(cx),
                                RetryAction::RestorePreview => this.rehearse_restore(cx),
                            })),
                    ))
                },
            )
            .into_any_element()
    }
}
