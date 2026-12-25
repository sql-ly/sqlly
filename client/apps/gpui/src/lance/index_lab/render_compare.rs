//! The candidate comparison tab (cost preview, outcomes, cross-candidate
//! frontier, source-unchanged check, apply) and the storage tab (fragment
//! statistics and the sampled distribution estimate).

use crate::lance::view_support::beside_inputs;
use crate::lance::view_support::{DisabledWhy as _, WholePointSize as _, reason, writes_off_key};
use gpui_component::input::Input as TextInput;

use super::comparison::candidate_validation_text;
use super::*;

fn small(text: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .child(text)
        .into_any_element()
}

fn mib(bytes: u64) -> String {
    crate::localization::decimal(bytes as f64 / (1024.0 * 1024.0), 1)
}

/// A sample size in MiB: two decimals below 1 MiB, so a sub-megabyte
/// sample does not read as 0.0.
fn sample_mib(bytes: u64) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    crate::localization::decimal(mib, if mib < 1.0 { 2 } else { 1 })
}

impl IndexLabView {
    fn render_candidate_form(&mut self, busy: bool, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.index_lab.family_label",
                        Select::new(&self.rehearsal_family_select)
                            .w(px(Theme::scaled(145.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.index_lab.partitions_label",
                        TextInput::new(&self.partitions_input)
                            .w(px(Theme::scaled(90.0)))
                            .into_any_element(),
                    ))
                    .children(self.rehearsal_form.family.uses_sub_vectors().then(|| {
                        field(
                            "lance.index_lab.sub_vectors_label",
                            TextInput::new(&self.sub_vectors_input)
                                .w(px(Theme::scaled(88.0)))
                                .into_any_element(),
                        )
                    }))
                    .children(self.rehearsal_form.family.uses_hnsw().then(|| {
                        field(
                            "lance.index_lab.hnsw_m_label",
                            TextInput::new(&self.hnsw_m_input)
                                .w(px(Theme::scaled(72.0)))
                                .into_any_element(),
                        )
                    }))
                    .children(self.rehearsal_form.family.uses_hnsw().then(|| {
                        field(
                            "lance.index_lab.ef_construction_label",
                            TextInput::new(&self.ef_construction_input)
                                .w(px(Theme::scaled(104.0)))
                                .into_any_element(),
                        )
                    }))
                    .child(field(
                        "lance.index_lab.metric_label",
                        Select::new(&self.rehearsal_metric_select)
                            .w(px(Theme::scaled(110.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.index_lab.index_name_label",
                        TextInput::new(&self.index_name_input)
                            .w(px(Theme::scaled(240.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("index-lab-add-candidate")
                            .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                            .label(crate::localization::text(
                                "lance.index_lab.add_candidate_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.add_candidate(cx))),
                    ))
                    .child(beside_inputs(
                        Button::new("index-lab-remove-candidate")
                            .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(
                                || {
                                    reason(
                                        self.candidate_grid.is_none(),
                                        "lance.disabled_reason.index_no_candidates",
                                    )
                                },
                            ))
                            .label(crate::localization::text(
                                "lance.index_lab.remove_candidate_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.remove_candidate(cx))),
                    )),
            )
            .child(resizable_pane(
                "lance.index_lab.candidates_label",
                self.candidate_grid.as_ref(),
                "lance.index_lab.no_candidates",
                130.0,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.index_lab.workspace_label",
                        if self.workspace_editing {
                            TextInput::new(&self.workspace_input)
                                .w(px(Theme::scaled(360.0)))
                                .into_any_element()
                        } else {
                            self.temporary_workspace(cx)
                        },
                    ))
                    .child(field(
                        "lance.index_lab.copy_limit_label",
                        TextInput::new(&self.copy_limit_input)
                            .w(px(Theme::scaled(90.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("index-lab-preview-cost")
                            .disabled_why(
                                reason(busy, "lance.disabled_reason.busy")
                                    .or_else(|| {
                                        reason(
                                            self.historical(),
                                            "lance.disabled_reason.historical",
                                        )
                                    })
                                    .or_else(|| {
                                        reason(
                                            self.prepared.is_none(),
                                            "lance.disabled_reason.index_needs_sample",
                                        )
                                    }),
                            )
                            .label(crate::localization::text(
                                "lance.index_lab.preview_cost_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.preview_candidates(cx))),
                    ))
                    .child(beside_inputs(
                        Button::new("index-lab-compare-candidates")
                            .primary()
                            .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(
                                || {
                                    reason(
                                        !self
                                            .cost_preview
                                            .as_ref()
                                            .is_some_and(|(_, preview)| preview.within_capacity),
                                        "lance.disabled_reason.index_needs_cost",
                                    )
                                },
                            ))
                            .label(crate::localization::text("lance.index_lab.compare_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.compare_candidates(cx))),
                    ))
                    .child(beside_inputs(
                        Button::new("index-lab-discard-copy")
                            .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(
                                || {
                                    reason(
                                        self.workspace_in_use.is_none(),
                                        "lance.disabled_reason.index_no_copy",
                                    )
                                },
                            ))
                            .label(crate::localization::text(
                                "lance.index_lab.discard_copy_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.discard_copies(cx))),
                    )),
            )
            .into_any_element()
    }

    /// The default workspace as "Temporary folder" with its full path on
    /// hover, at input height, and a Change button that opens the field.
    fn temporary_workspace(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::tooltip::AppTooltip as _;
        div()
            .h_8()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .id("index-lab-workspace-temporary")
                    .child(crate::localization::text(
                        "lance.index_lab.workspace_temporary",
                    ))
                    .app_tooltip_text(crate::localization::format(
                        "lance.index_lab.workspace_temporary_tooltip",
                        &[("path", self.workspace.as_str())],
                    )),
            )
            .child(
                Button::new("index-lab-workspace-change")
                    .ghost()
                    .small_whole()
                    .label(crate::localization::text(
                        "lance.index_lab.workspace_change_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.workspace_editing = true;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_cost_preview(&self) -> Option<AnyElement> {
        let (_, preview) = self.cost_preview.as_ref()?;
        let mut column = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .child(small(if preview.copies == 1 {
                crate::localization::format(
                    "lance.index_lab.cost_measured_one",
                    &[
                        ("files", &crate::localization::count(preview.source_files)),
                        ("mib", &mib(preview.source_bytes)),
                        ("version", &preview.source_version.to_string()),
                        ("total", &mib(preview.total_copy_bytes)),
                        ("limit", &mib(preview.capacity_limit_bytes)),
                    ],
                )
            } else {
                crate::localization::format(
                    "lance.index_lab.cost_measured",
                    &[
                        ("files", &crate::localization::count(preview.source_files)),
                        ("mib", &mib(preview.source_bytes)),
                        ("version", &preview.source_version.to_string()),
                        ("copies", &crate::localization::count(preview.copies)),
                        ("total", &mib(preview.total_copy_bytes)),
                        ("limit", &mib(preview.capacity_limit_bytes)),
                    ],
                )
            }));
        column = column.child(match preview.estimated_copy_seconds {
            Some(seconds) => small(estimated_copy_time_text(
                seconds,
                &sample_mib(preview.sample_bytes_copied),
            )),
            None => note_text("lance.index_lab.cost_time_unavailable"),
        });
        if !preview.within_capacity {
            column = column.child(warning_text(
                crate::localization::text("lance.index_lab.cost_over_limit").to_string(),
            ));
        }
        // The service's caveats are English; the app words the one that
        // always applies (the over-limit case has its warning above).
        column = column.child(note_text("lance.index_lab.cost_sizes_note"));
        Some(column.into_any_element())
    }

    pub(super) fn render_rehearsal(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.rehearsal_operation.is_active() || self.apply_operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        body = body.child(note_text("lance.index_lab.compare_intro"));
        body = body.child(self.render_candidate_form(busy, cx));
        if let Some(element) = self.render_validation() {
            body = body.child(element);
        }
        if let Some(error) = self.candidate_validation {
            body = body.child(warning_text(candidate_validation_text(error)));
        }
        body = body.children(self.render_cost_preview());
        let Some(comparison) = self.comparison.as_ref() else {
            return body.into_any_element();
        };
        // Plain text, not `status_line`: the body already insets its
        // content by 12 points, and the line's own inset doubled it.
        let (source_key, source_color) = if comparison.source_unchanged {
            ("lance.index_lab.source_unchanged", Theme::success())
        } else {
            ("lance.index_lab.source_changed", Theme::error())
        };
        body = body.child(
            div()
                .text_color(source_color)
                .child(crate::localization::text(source_key)),
        );
        body = body.child(small(crate::localization::format(
            "lance.index_lab.source_fingerprint",
            &[
                (
                    "files",
                    &crate::localization::count(comparison.source_after.files),
                ),
                ("mib", &mib(comparison.source_after.bytes)),
                (
                    "digest",
                    &format!("{:016x}", comparison.source_after.digest),
                ),
                ("version", &comparison.source_after.head_version.to_string()),
            ],
        )));
        if comparison.failed_candidates > 0 {
            body = body.child(warning_text(crate::localization::format(
                "lance.index_lab.failed_candidates",
                &[(
                    "count",
                    &crate::localization::count(comparison.failed_candidates),
                )],
            )));
        }
        // The service's caveats are fixed English sentences (its failed
        // count is the warning above); word them from the catalog.
        if !comparison.caveats.is_empty() {
            body = body
                .child(note_text("lance.index_lab.rehearsal_copy_caveat"))
                .child(note_text("lance.index_lab.rehearsal_latency_caveat"));
        }
        body = body.child(resizable_pane(
            "lance.index_lab.outcomes_label",
            self.outcome_grid.as_ref(),
            "lance.index_lab.no_outcomes",
            150.0,
            cx,
        ));
        body = body.child(note_text("lance.index_lab.frontier_recorded_note"));
        // Chart above, Configurations full width under it (side by side the
        // grid's columns were cut off).
        body = body
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .child(chart_pane(Arc::clone(&self.rehearsal_chart))),
            )
            .child(sized_grid_pane(
                "lance.index_lab.configurations_label",
                self.rehearsal_grid.as_ref(),
                "lance.index_lab.no_configurations",
                CHART_PANE_HEIGHT,
                cx,
            ));
        body = body.child(section_label("lance.index_lab.apply_label"));
        if !self.can_write {
            body = body.child(note_text(if self.cloud {
                "lance.disabled_reason.cloud_read_only"
            } else {
                "lance.index_lab.apply_not_allowed"
            }));
        }
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Button::new("index-lab-start-apply")
                        .primary()
                        .disabled_why(
                            reason(!self.can_write, writes_off_key(self.cloud))
                                .or_else(|| {
                                    reason(
                                        self.catalog.is_none(),
                                        "lance.disabled_reason.index_needs_catalog",
                                    )
                                })
                                .or_else(|| {
                                    reason(
                                        busy || self.apply_review.is_some(),
                                        "lance.disabled_reason.busy",
                                    )
                                }),
                        )
                        .label(crate::localization::text("lance.index_lab.apply_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.start_apply(cx))),
                )
                .child(
                    Button::new("index-lab-export-rehearsal")
                        .disabled_why(reason(
                            self.export_operation.is_active(),
                            "lance.disabled_reason.busy",
                        ))
                        .label(crate::localization::text(
                            "lance.index_lab.export_rehearsal_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.export_report(true, cx))),
                ),
        );
        if let Some(review) = &self.apply_review {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(6.0)))
                    .p(px(Theme::scaled(8.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(Theme::scaled(6.0)))
                    .child(note(review.preview.summary.clone()))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_end()
                            .gap(px(Theme::scaled(8.0)))
                            .child(field(
                                "lance.index_lab.apply_hash_label",
                                div()
                                    .h(px(Theme::scaled(28.0)))
                                    .flex()
                                    .items_center()
                                    .text_size(px(Theme::font_size_ratio(0.85)))
                                    .child(review.preview.operation_hash.clone())
                                    .into_any_element(),
                            ))
                            .child(field(
                                "lance.index_lab.apply_confirm_label",
                                Input::new(&self.apply_hash_input)
                                    .w(px(Theme::scaled(260.0)))
                                    .into_any_element(),
                            ))
                            .child(
                                Checkbox::new("index-lab-apply-approval")
                                    .label(crate::localization::text(
                                        "lance.index_lab.apply_approval_label",
                                    ))
                                    .checked(review.one_time_approval)
                                    .disabled(self.apply_operation.is_active())
                                    .on_click(cx.listener(|this, approved: &bool, _window, cx| {
                                        this.set_apply_approval(*approved, cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(Theme::scaled(8.0)))
                            .child(
                                Button::new("index-lab-commit-apply")
                                    .primary()
                                    .disabled_why(
                                        reason(
                                            self.apply_operation.is_active(),
                                            "lance.disabled_reason.busy",
                                        )
                                        .or_else(|| {
                                            reason(
                                                !review.can_commit(),
                                                "lance.disabled_reason.index_needs_approval",
                                            )
                                        }),
                                    )
                                    .label(crate::localization::text(
                                        "lance.index_lab.commit_button",
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| this.commit_apply(cx))),
                            )
                            .child(
                                Button::new("index-lab-cancel-apply")
                                    .disabled_why(reason(
                                        self.apply_operation.is_active(),
                                        "lance.disabled_reason.busy",
                                    ))
                                    .label(crate::localization::text(
                                        "lance.index_lab.cancel_apply_button",
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| this.cancel_apply(cx))),
                            ),
                    ),
            );
        }
        if let Some(receipt) = &self.apply_receipt {
            body = body.child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::success())
                    .child(crate::localization::format(
                        "lance.index_lab.applied",
                        &[
                            (
                                "previous",
                                &receipt
                                    .previous_version
                                    .map_or("—".into(), |version| version.to_string()),
                            ),
                            (
                                "new",
                                &receipt
                                    .new_version
                                    .map_or("—".into(), |version| version.to_string()),
                            ),
                        ],
                    )),
            );
        }
        body.into_any_element()
    }

    pub(super) fn render_storage(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        Button::new("index-lab-load-fragments")
                            .disabled_why(reason(
                                self.storage_operation.is_active(),
                                "lance.disabled_reason.busy",
                            ))
                            .label(crate::localization::text(
                                "lance.index_lab.load_fragments_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.load_fragments(cx))),
                    )
                    .child(
                        Button::new("index-lab-estimate-distribution")
                            .disabled_why(
                                reason(
                                    self.estimate_operation.is_active(),
                                    "lance.disabled_reason.busy",
                                )
                                .or_else(|| {
                                    reason(
                                        self.form.vector_column.is_none(),
                                        "lance.disabled_reason.index_needs_vector",
                                    )
                                }),
                            )
                            .label(crate::localization::text(
                                "lance.index_lab.estimate_distribution_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.estimate_distribution(cx))),
                    ),
            );
        body = body.child(section_label("lance.index_lab.fragments_label"));
        match &self.fragments {
            None => body = body.child(note_text("lance.index_lab.no_fragments")),
            Some(statistics) => {
                body = body.child(small(crate::localization::format(
                    "lance.index_lab.fragments_summary",
                    &[
                        (
                            "fragments",
                            &crate::localization::count(statistics.fragment_count),
                        ),
                        ("version", &statistics.version.to_string()),
                        (
                            "live",
                            &crate::localization::count(statistics.total_live_rows),
                        ),
                        (
                            "deleted",
                            &crate::localization::count(statistics.total_deleted_rows),
                        ),
                        (
                            "bytes",
                            &statistics
                                .total_data_bytes
                                .map(mib)
                                .unwrap_or_else(|| "?".into()),
                        ),
                    ],
                )));
                let size_key = match statistics.size_source {
                    sqlly_services::index_lab::SizeSource::Manifest => {
                        "lance.index_lab.size_source_manifest"
                    }
                    sqlly_services::index_lab::SizeSource::FileSystem => {
                        "lance.index_lab.size_source_filesystem"
                    }
                    sqlly_services::index_lab::SizeSource::Incomplete => {
                        "lance.index_lab.size_source_incomplete"
                    }
                };
                body = body.child(note_text(size_key));
                if let Some(spread) = &statistics.live_row_spread {
                    body = body.child(small(crate::localization::format(
                        "lance.index_lab.fragments_spread",
                        &[
                            ("min", &spread.min.to_string()),
                            ("max", &spread.max.to_string()),
                            ("mean", &crate::localization::decimal(spread.mean, 1)),
                            (
                                "cv",
                                &spread
                                    .coefficient_of_variation
                                    .map(|cv| crate::localization::decimal(cv, 3))
                                    .unwrap_or_default(),
                            ),
                        ],
                    )));
                }
                if statistics.fragments_truncated {
                    body = body.child(warning_text(crate::localization::format(
                        "lance.index_lab.fragments_truncated",
                        &[(
                            "shown",
                            &crate::localization::count(statistics.fragments.len()),
                        )],
                    )));
                }
                body = body.child(note(statistics.source.clone()));
                body = body.child(resizable_pane(
                    "lance.index_lab.fragment_grid_label",
                    self.fragment_grid.as_ref(),
                    "lance.index_lab.no_fragment_rows",
                    200.0,
                    cx,
                ));
            }
        }
        body = body.child(section_label("lance.index_lab.distribution_label"));
        let Some(estimate) = &self.distribution else {
            return body
                .child(note_text("lance.index_lab.no_distribution"))
                .into_any_element();
        };
        body = body.child(warning_text(crate::localization::format(
            "lance.index_lab.distribution_estimate",
            &[
                ("sample", &crate::localization::count(estimate.sample_size)),
                ("rows", &crate::localization::count(estimate.rows_scanned)),
                ("seed", &estimate.seed.to_string()),
                ("version", &estimate.version.to_string()),
            ],
        )));
        if estimate.scan_limited {
            body = body.child(note_text("lance.index_lab.distribution_scan_limited"));
        }
        if let Some(density) = &estimate.density {
            let value = |v: Option<f64>| {
                v.map(|v| crate::localization::decimal(v, 4))
                    .unwrap_or_default()
            };
            body = body.child(small(crate::localization::format(
                "lance.index_lab.distribution_density",
                &[
                    ("k", &density.k.to_string()),
                    ("p10", &value(density.nearest_p10)),
                    ("p50", &value(density.nearest_p50)),
                    ("p90", &value(density.nearest_p90)),
                ],
            )));
        }
        match &estimate.skew {
            Some(skew) => {
                body = body.child(small(crate::localization::format(
                    "lance.index_lab.distribution_skew",
                    &[
                        ("partitions", &crate::localization::count(skew.partitions)),
                        ("empty", &crate::localization::count(skew.empty_clusters)),
                        (
                            "ratio",
                            &crate::localization::decimal(skew.max_over_mean, 2),
                        ),
                        (
                            "cv",
                            &crate::localization::decimal(skew.coefficient_of_variation, 3),
                        ),
                        (
                            "sizes",
                            &skew
                                .cluster_sizes
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(", "),
                        ),
                    ],
                )));
            }
            None => body = body.child(note_text("lance.index_lab.no_skew")),
        }
        // The service's caveats repeat the sample size and the scan limit
        // shown above in English; only the k-means one is new.
        if !estimate.caveats.is_empty() {
            body = body.child(note_text("lance.index_lab.skew_kmeans_caveat"));
        }
        body.into_any_element()
    }
}

/// The rehearsal's estimated copy time. A time that would round to 0.0 s
/// reads "under 0.1 s", not "about 0.0 s".
pub(super) fn estimated_copy_time_text(seconds: f64, sample_mib: &str) -> String {
    const SMALLEST: f64 = 0.1;
    if seconds < SMALLEST - 0.05 {
        crate::localization::format(
            "lance.index_lab.cost_estimated_time_under",
            &[
                (
                    "seconds",
                    crate::localization::decimal(SMALLEST, 1).as_str(),
                ),
                ("sample", sample_mib),
            ],
        )
    } else {
        crate::localization::format(
            "lance.index_lab.cost_estimated_time",
            &[
                ("seconds", crate::localization::decimal(seconds, 1).as_str()),
                ("sample", sample_mib),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::estimated_copy_time_text;

    #[test]
    fn a_copy_time_that_rounds_to_zero_reads_under_a_tenth() {
        let _german = crate::localization::test_language(sqlly_i18n::Language::German);
        let tiny = estimated_copy_time_text(0.02, "0,23");
        assert!(tiny.contains("< 0,1 s"), "{tiny}");
        assert!(!tiny.contains("0,0 s"), "{tiny}");
        let normal = estimated_copy_time_text(2.34, "0,23");
        assert!(normal.contains("etwa 2,3 s"), "{normal}");
    }
}
