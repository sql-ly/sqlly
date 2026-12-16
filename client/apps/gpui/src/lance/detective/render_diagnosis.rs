//! The diagnosis tree with its evidence, and the counterfactual tab.

use super::*;
use crate::lance::view_support::WholePointSize as _;

impl RetrievalDetectiveView {
    pub(super) fn render_diagnosis(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let toolbar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(6.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(beside_inputs(if self.diagnosis_operation.is_active() {
                cancel_button(
                    "detective-cancel-diagnosis",
                    "lance.detective.cancel_diagnosis_button",
                    self.diagnosis_operation.phase() == OperationPhase::CancelRequested,
                    cx.listener(|this, _, _, cx| {
                        this.diagnosis_operation.cancel();
                        cx.notify();
                    }),
                )
            } else {
                primary_row_button(
                    "detective-run-diagnosis",
                    "lance.detective.run_diagnosis_button",
                    false,
                    cx.listener(|this, _, _, cx| this.run_diagnosis(cx)),
                )
            }))
            .child(beside_inputs(
                disabled_because(
                    Button::new("detective-export-replay"),
                    self.export_block_reason(),
                )
                .label(crate::localization::text(
                    "lance.detective.export_replay_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.export_replay(cx))),
            ))
            .child(field(
                "lance.detective.code_language_label",
                Select::new(&self.export_language_select)
                    .w(px(Theme::scaled(140.0)))
                    .into_any_element(),
            ))
            .child(beside_inputs(
                disabled_because(
                    Button::new("detective-export-code"),
                    self.export_block_reason(),
                )
                .label(crate::localization::text(
                    "lance.detective.export_code_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.export_code(cx))),
            ))
            .into_any_element();
        let body = if let Some(error) = &self.diagnosis_error {
            self.render_error(error, DetectiveOperation::Diagnosis, cx)
        } else if self.diagnosis_operation.is_active()
            || self.diagnosis_operation.phase() == OperationPhase::Cancelled
        {
            self.render_operation(DetectiveOperation::Diagnosis, cx)
        } else if self.diagnosis.is_some() {
            self.render_diagnosis_content(cx)
        } else {
            self.render_diagnosis_next_step(cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(toolbar)
            .children(self.validation.as_ref().map(validation_text))
            .children(self.render_export_status())
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_diagnosis_content(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(diagnosis) = &self.diagnosis else {
            return div().into_any_element();
        };
        let original = diagnosis.report.case().original_run();
        let original_panel = panel(
            "lance.detective.original_results_title",
            if original.outcome().observed_hits().is_empty() {
                self.render_empty("lance.detective.original_results_empty")
            } else if let Some(grid) = &self.original_grid {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(filling_grid(grid))
                    .into_any_element()
            } else {
                self.render_empty("lance.detective.original_results_empty")
            },
        );
        let verdict = self.render_verdict(diagnosis);
        let expected_body = match (&diagnosis.expected_record, &self.expected_grid) {
            (Some(table), _) if table.rows.is_empty() => {
                self.render_empty("lance.detective.expected_record_missing")
            }
            (Some(_), Some(grid)) => div()
                .flex_1()
                .min_h_0()
                .child(filling_grid(grid))
                .into_any_element(),
            (Some(_), None) => self.render_empty("lance.detective.expected_record_unavailable"),
            (None, _) => self.render_empty("lance.detective.expected_record_unavailable"),
        };
        let expected_panel = panel(
            "lance.detective.expected_record_title",
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(expected_body)
                .into_any_element(),
        );
        let grids = div()
            .flex()
            .flex_row()
            .h(px(Theme::scaled(230.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(grid_column(original_panel))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .border_l_1()
                    .border_color(Theme::border())
                    .child(expected_panel),
            )
            .into_any_element();
        let tree_and_details = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .w(px(Theme::scaled(330.0)))
                    .h_full()
                    .overflow_y_scrollbar()
                    .border_r_1()
                    .border_color(Theme::border())
                    .children(self.render_diagnostic_tree(cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scrollbar()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(8.0)))
                    .children(self.render_evidence_details(cx)),
            )
            .into_any_element();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(verdict)
            .child(grids)
            .child(tree_and_details)
            .into_any_element()
    }

    pub(super) fn render_diagnostic_tree(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(tree) = self.tree.as_ref() else {
            return Vec::new();
        };
        let selected = self.selected_check.as_deref();
        let mut output = vec![
            self.render_blockers(tree, cx),
            div()
                .flex()
                .flex_row()
                .gap(px(Theme::scaled(4.0)))
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(3.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(
                    Button::new("detective-expand-all")
                        .label(crate::localization::text(
                            "lance.detective.expand_all_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(tree) = &this.tree {
                                this.expansion.expand_all(tree);
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("detective-collapse-all")
                        .label(crate::localization::text(
                            "lance.detective.collapse_all_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.expansion.collapse_all();
                            cx.notify();
                        })),
                )
                .into_any_element(),
        ];
        for (index, row) in visible_rows(tree, &self.expansion).into_iter().enumerate() {
            match row {
                TreeRow::Stage {
                    stage,
                    status,
                    check_count,
                    expanded,
                } => output.push(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(Theme::scaled(6.0)))
                        // 4 + the ghost button's 8: the chevron at 12.
                        .pl(px(Theme::scaled(4.0)))
                        .pr(px(Theme::scaled(12.0)))
                        .py(px(Theme::scaled(3.0)))
                        .child(
                            Button::new(("detective-stage", index))
                                .ghost()
                                .small_whole()
                                .icon(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .label(crate::localization::text(stage_key(stage)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.expansion.toggle(stage);
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(Theme::scaled(6.0)))
                                .child(status_badge(status))
                                .child(
                                    div()
                                        .text_size(px(Theme::font_size_ratio(0.75)))
                                        .text_color(Theme::text_dim())
                                        .child(group_count_text(expanded, check_count)),
                                ),
                        )
                        .into_any_element(),
                ),
                TreeRow::Check { check, .. } => {
                    let check_id = check.check_id.as_str().to_owned();
                    let selected_now = selected == Some(check_id.as_str());
                    output.push(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(Theme::scaled(6.0)))
                            .pl(px(Theme::scaled(24.0)))
                            .pr(px(Theme::scaled(12.0)))
                            .py(px(Theme::scaled(2.0)))
                            .when(selected_now, |row| row.bg(Theme::selection()))
                            .child(
                                Button::new(("detective-diagnostic-check", index))
                                    .ghost()
                                    .small_whole()
                                    .label(crate::localization::text(check_key(&check_id)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_check(check_id.clone(), cx);
                                    })),
                            )
                            .child(status_badge(check.status))
                            // A check that did not run has no source; its
                            // status already says "Not run".
                            .children(check.source.map(|source| {
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.72)))
                                    .text_color(Theme::text_dim())
                                    .child(crate::localization::text(source_key(source)))
                            }))
                            .into_any_element(),
                    );
                }
            }
        }
        output
    }

    /// The answer first: where the expected record sits against the
    /// ranking, then the top suspected blocker, in one plain sentence.
    fn render_verdict(&self, diagnosis: &DetectiveDiagnosis) -> AnyElement {
        let record = diagnosis.report.case().target().record_id.as_str();
        let placement = expected_placement(&diagnosis.report).case();
        let placement_text = match placement {
            PlacementCase::InResults { rank, count } => crate::localization::format(
                "lance.detective.expected_rank_in_results",
                &[
                    ("record", record.to_owned()),
                    ("rank", rank.to_string()),
                    ("count", crate::localization::count(count)),
                ],
            ),
            PlacementCase::BelowCutoff { top_k, rank, gap } => crate::localization::format(
                "lance.detective.expected_rank_below_cutoff",
                &[
                    ("record", record.to_owned()),
                    ("top_k", crate::localization::count(top_k)),
                    ("rank", rank.to_string()),
                    ("gap", crate::localization::count(gap)),
                ],
            ),
            PlacementCase::InsideCutoff { top_k, rank } => crate::localization::format(
                "lance.detective.expected_rank_inside_cutoff",
                &[
                    ("record", record.to_owned()),
                    ("top_k", crate::localization::count(top_k)),
                    ("rank", rank.to_string()),
                ],
            ),
            PlacementCase::Unknown { top_k } => crate::localization::format(
                "lance.detective.expected_rank_unknown",
                &[("record", record.to_owned()), ("top_k", top_k.to_string())],
            ),
        };
        // Opened from a trace that lost the record after retrieval, and the
        // checks agree retrieval was fine: one verdict naming that stage,
        // with no retrieval check put forward as the cause.
        let reconciled = lost_after_retrieval(
            expected_placement(&diagnosis.report),
            record,
            self.trace_finding.as_ref(),
        )
        .map(|lost| {
            let mut args = vec![
                ("record", record.to_owned()),
                ("rank", lost.rank.to_string()),
                ("top_k", crate::localization::count(lost.top_k)),
                ("stage", crate::lance::traces::trace_stage_label(lost.stage)),
            ];
            if let Some((traced_rank, returned)) = lost.traced {
                args.push(("traced_rank", traced_rank.to_string()));
                args.push(("returned", crate::localization::count(returned)));
            }
            // The traced run and the exact re-run can rank it differently:
            // name both, so the verdict agrees with the Original results grid.
            let key = match (lost.reason, lost.traced.is_some()) {
                (Some(reason), traced) => {
                    args.push((
                        "reason",
                        crate::lance::traces::trace_drop_reason_label(reason),
                    ));
                    if traced {
                        "lance.detective.verdict_lost_after_retrieval_two_ranks_reason"
                    } else {
                        "lance.detective.verdict_lost_after_retrieval_reason"
                    }
                }
                (None, true) => "lance.detective.verdict_lost_after_retrieval_two_ranks",
                (None, false) => "lance.detective.verdict_lost_after_retrieval",
            };
            crate::localization::format(key, &args)
        });
        if let Some(text) = reconciled {
            return div()
                .px(px(Theme::scaled(12.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(verdict_line(text, VerdictTone::Warning))
                .into_any_element();
        }
        let cause = self.tree.as_ref().and_then(likely_cause).map(|check_id| {
            let stage = self
                .tree
                .as_ref()
                .and_then(|tree| stage_of(tree, &check_id))
                .unwrap_or(DetectiveStage::Other);
            crate::localization::format(
                "lance.detective.verdict_cause",
                &[
                    ("check", crate::localization::text(check_key(&check_id))),
                    ("stage", crate::localization::text(stage_key(stage))),
                ],
            )
        });
        let tone = verdict_tone(placement, cause.is_some());
        let text = match cause {
            Some(cause) => format!("{placement_text} {cause}"),
            None => placement_text,
        };
        // Opened from RAG Traces: what the trace says about the same
        // record, so the two tools' answers read together.
        let trace_finding = self
            .trace_finding
            .as_ref()
            .filter(|finding| finding.record() == record)
            .map(|finding| {
                div()
                    .pb(px(Theme::scaled(6.0)))
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(finding.text())
            });
        div()
            .px(px(Theme::scaled(12.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(verdict_line(text, tone))
            .children(trace_finding)
            .into_any_element()
    }

    /// Suspected checks in pipeline order, numbered; each opens its evidence.
    fn render_blockers(&self, tree: &EvidenceTree, cx: &mut Context<Self>) -> AnyElement {
        let blockers = tree.blockers();
        // `items_start`: a stretched ghost button centres its label, which
        // turned the ranked list into a centred column.
        let mut list = div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(Theme::scaled(2.0)))
            // The ghost buttons pad their icon by 8 points: inset the list
            // by 4 and its text by 8 more, so the title, the empty note and
            // each blocker's icon all start 12 points in, like the panel.
            .px(px(Theme::scaled(4.0)))
            .py(px(Theme::scaled(6.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .px(px(Theme::scaled(8.0)))
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("lance.detective.blockers_title")),
            );
        if blockers.is_empty() {
            list = list.child(
                div()
                    .px(px(Theme::scaled(8.0)))
                    .text_size(px(Theme::font_size_ratio(0.78)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("lance.detective.blockers_empty")),
            );
        }
        for (rank, check) in blockers.into_iter().enumerate() {
            let check_id = check.check_id.as_str().to_owned();
            let stage = stage_of(tree, &check_id).unwrap_or(DetectiveStage::Other);
            list = list.child(
                Button::new(("detective-blocker", rank))
                    .ghost()
                    .small_whole()
                    .icon(status_icon(check.status))
                    .label(crate::localization::format(
                        "lance.detective.blocker_item",
                        &[
                            ("rank", &(rank + 1).to_string()),
                            ("check", &crate::localization::text(check_key(&check_id))),
                            ("stage", &crate::localization::text(stage_key(stage))),
                        ],
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_check(check_id.clone(), cx);
                    })),
            );
        }
        list.into_any_element()
    }

    fn ensure_evidence_cache(&mut self) {
        let Some((selected, evidence_index, cf_index)) = (|| {
            let diagnosis = self.diagnosis.as_ref()?;
            let tree = self.tree.as_ref()?;
            let selected = self.selected_check.as_deref()?;
            let check = tree
                .stages
                .iter()
                .flat_map(|stage| &stage.checks)
                .find(|check| check.check_id.as_str() == selected)?;
            diagnosis.report.evidence().get(check.evidence_index)?;
            let cf_index = self
                .selected_counterfactual
                .filter(|index| check.counterfactual_query_indices.contains(index));
            Some((selected.to_owned(), check.evidence_index, cf_index))
        })() else {
            self.evidence_cache = None;
            return;
        };

        let diagnosis = self.diagnosis.as_ref().expect("diagnosis verified above");
        let evidence = &diagnosis.report.evidence()[evidence_index];
        let key = EvidenceCacheKey {
            diagnosis_revision: self.diagnosis_revision,
            selected_check: selected,
            chrome_revision: crate::localization::chrome_revision(),
        };

        let rebuild_base = self
            .evidence_cache
            .as_ref()
            .is_none_or(|cache| cache.key != key);
        if rebuild_base {
            let split = |value: &Option<serde_json::Value>| {
                value.as_ref().map(readable_split).unwrap_or_default()
            };
            let (expected_plain, expected_internal) = split(&evidence.expected);
            let (actual_plain, actual_internal) = split(&evidence.actual);
            let (scope_plain, scope_internal) = readable_map_split(&evidence.scope);
            let internal: Vec<String> = expected_internal
                .into_iter()
                .chain(actual_internal)
                .chain(scope_internal)
                .collect();
            self.evidence_cache = Some(EvidenceRenderCache {
                key,
                expected_plain: expected_plain.join("\n"),
                actual_plain: actual_plain.join("\n"),
                scope_plain: scope_plain.join("\n"),
                internal: internal.join("\n"),
                raw_json: None,
                counterfactual: None,
            });
        }

        let cache = self
            .evidence_cache
            .as_mut()
            .expect("evidence cache initialized");
        if self.raw_open && cache.raw_json.is_none() {
            cache.raw_json = Some(bounded_json(evidence));
        }
        match cf_index {
            Some(query_index) => {
                let stale = cache
                    .counterfactual
                    .as_ref()
                    .is_none_or(|(cached_index, _)| *cached_index != query_index);
                if stale {
                    let search_lines = diagnosis
                        .report
                        .counterfactual_queries()
                        .get(query_index)
                        .and_then(|query| query.search.as_ref())
                        .and_then(|search| serde_json::to_value(search).ok())
                        .map(|value| readable_lines(&value));
                    cache.counterfactual = Some((query_index, search_lines));
                }
            }
            None => {
                cache.counterfactual = None;
            }
        }
    }

    pub(super) fn render_evidence_details(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.ensure_evidence_cache();
        let found = (|| {
            let diagnosis = self.diagnosis.as_ref()?;
            let tree = self.tree.as_ref()?;
            let selected = self.selected_check.as_deref()?;
            let check = tree
                .stages
                .iter()
                .flat_map(|stage| &stage.checks)
                .find(|check| check.check_id.as_str() == selected)?;
            let evidence = diagnosis.report.evidence().get(check.evidence_index)?;
            let cache = self.evidence_cache.as_ref()?;
            Some((diagnosis, tree, check, evidence, cache))
        })();
        let Some((diagnosis, tree, check, evidence, cache)) = found else {
            return vec![self.render_empty("lance.detective.select_evidence")];
        };
        let stage = stage_of(tree, check.check_id.as_str()).unwrap_or(DetectiveStage::Other);
        let mut rows =
            vec![
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .pb(px(Theme::scaled(8.0)))
                    .child(div().text_size(px(Theme::font_size())).child(
                        crate::localization::text(check_key(evidence.check_id.as_str())),
                    ))
                    .child(status_badge(evidence.status))
                    // The check's internal id and the evidence as recorded,
                    // for bug reports and replays: collapsed until asked for,
                    // and toggled from the heading so a long evidence list
                    // can never push the toggle below the pane's edge.
                    .child(div().flex_1())
                    .child(disclosure_toggle(
                        "detective-raw-toggle",
                        "lance.detective.evidence_raw_toggle",
                        self.raw_open,
                        cx.listener(|this, _, _, cx| {
                            this.raw_open = !this.raw_open;
                            if !this.raw_open {
                                this.evidence_notice = None;
                                if let Some(cache) = &mut this.evidence_cache {
                                    cache.raw_json = None;
                                }
                            }
                            cx.notify();
                        }),
                    ))
                    .into_any_element(),
                // The verdict above names the cause; this sentence says what
                // the selected check adds to it, before any field.
                div()
                    .pb(px(Theme::scaled(8.0)))
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .child(evidence_lead(
                        evidence.status,
                        &crate::localization::text(check_key(evidence.check_id.as_str())),
                    ))
                    .into_any_element(),
                detail_row(
                    "lance.detective.evidence_index_label",
                    crate::localization::format(
                        "lance.detective.evidence_index_value",
                        &[
                            ("index", &(check.evidence_index + 1).to_string()),
                            (
                                "total",
                                &crate::localization::count(diagnosis.report.evidence().len()),
                            ),
                        ],
                    ),
                ),
                detail_row(
                    "lance.detective.evidence_stage_label",
                    crate::localization::text(stage_key(stage)),
                ),
            ];
        // Without a source the check did not run, which the lead sentence says.
        if let Some(source) = evidence.source {
            rows.push(detail_row(
                "lance.detective.evidence_source_label",
                crate::localization::text(source_key(source)),
            ));
        }
        // Opened from the heading, the raw details show right under it.
        if self.raw_open
            && let Some(raw) = cache.raw_json.as_ref()
        {
            let mut raw_rows = Vec::new();
            let copied = raw.clone();
            raw_rows.push(detail_row(
                "lance.detective.evidence_check_id_label",
                evidence.check_id.as_str().to_owned(),
            ));
            let mut copy_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .pb(px(Theme::scaled(6.0)))
                .child(natural_width(
                    Button::new("detective-raw-copy")
                        .ghost()
                        .small_whole()
                        .icon(IconName::Copy)
                        .label(crate::localization::text(
                            "lance.detective.evidence_raw_copy",
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            op_host::copy_text_with_clipboard(copied.clone(), cx);
                            this.evidence_notice = Some(EvidenceNotice::RawCopied);
                            cx.notify();
                        })),
                ));
            if let Some(notice) = self.evidence_notice {
                let notice_key = match notice {
                    EvidenceNotice::RawCopied => "lance.detective.evidence_raw_copied",
                };
                copy_row = copy_row.child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.8)))
                        .text_color(Theme::success())
                        .child(crate::localization::text(notice_key)),
                );
            }
            raw_rows.push(copy_row.into_any_element());
            if !cache.internal.is_empty() {
                raw_rows.push(detail_row(
                    "lance.detective.evidence_internal_label",
                    cache.internal.clone(),
                ));
            }
            raw_rows.push(detail_row(
                "lance.detective.evidence_raw_label",
                raw.clone(),
            ));
            rows.splice(2..2, raw_rows);
        }
        if let Some(caveat) = &evidence.caveat {
            rows.push(detail_row(
                "lance.detective.evidence_caveat_label",
                caveat_text(caveat),
            ));
        }
        if let Some(unavailable) = &evidence.unavailable {
            rows.push(detail_row(
                "lance.detective.evidence_unavailable_label",
                unavailable_text(unavailable),
            ));
        }
        for (label, lines) in [
            (
                "lance.detective.evidence_expected_label",
                cache.expected_plain.as_str(),
            ),
            (
                "lance.detective.evidence_actual_label",
                cache.actual_plain.as_str(),
            ),
            (
                "lance.detective.evidence_scope_label",
                cache.scope_plain.as_str(),
            ),
        ] {
            if !lines.is_empty() {
                rows.push(detail_row(label, lines.to_owned()));
            }
        }
        let queries = diagnosis.report.counterfactual_queries();
        if !check.counterfactual_query_indices.is_empty() {
            rows.push(detail_row(
                "lance.detective.counterfactual_queries_label",
                crate::localization::text("lance.detective.counterfactual_queries_note"),
            ));
            let mut links = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(4.0)))
                .pb(px(Theme::scaled(8.0)));
            for &query_index in &check.counterfactual_query_indices {
                let Some(query) = queries.get(query_index) else {
                    continue;
                };
                links = links.child(
                    Button::new(("detective-counterfactual-query", query_index))
                        .ghost()
                        .small_whole()
                        .selected(self.selected_counterfactual == Some(query_index))
                        .label(crate::localization::format(
                            "lance.detective.counterfactual_query_link",
                            &[(
                                "kind",
                                &crate::localization::text(counterfactual_kind_key(query.kind)),
                            )],
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_counterfactual = Some(query_index);
                            cx.notify();
                        })),
                );
            }
            rows.push(links.into_any_element());
            if let Some(query) = self
                .selected_counterfactual
                .filter(|index| check.counterfactual_query_indices.contains(index))
                .and_then(|index| queries.get(index))
            {
                let cached_search = cache
                    .counterfactual
                    .as_ref()
                    .and_then(|(_, search_lines)| search_lines.as_deref());
                rows.extend(counterfactual_query_rows(query, cached_search));
            }
        }
        rows
    }

    pub(super) fn render_counterfactual(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let value_control = match self.counterfactual_parameter {
            CounterfactualParameter::TopK => Input::new(&self.counterfactual_top_k_input)
                .w(px(Theme::scaled(100.0)))
                .into_any_element(),
            CounterfactualParameter::Execution => {
                Select::new(&self.counterfactual_execution_select)
                    .w(px(Theme::scaled(160.0)))
                    .into_any_element()
            }
            CounterfactualParameter::FilterStage => Select::new(&self.counterfactual_filter_select)
                .w(px(Theme::scaled(160.0)))
                .into_any_element(),
            CounterfactualParameter::FilterValue => {
                Input::new(&self.counterfactual_filter_value_input)
                    .w(px(Theme::scaled(240.0)))
                    .into_any_element()
            }
        };
        // The filter whose value is edited, so the user sees what changes.
        let original_filter =
            (self.counterfactual_parameter == CounterfactualParameter::FilterValue).then(|| {
                let text = match self.original_run.as_ref().and_then(editable_filter) {
                    Some(filter) => crate::localization::format(
                        "lance.detective.original_filter_label",
                        &[("filter", filter)],
                    ),
                    None => crate::localization::text("lance.detective.no_editable_filter"),
                };
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(text)
                    .into_any_element()
            });
        let controls = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(field(
                "lance.detective.counterfactual_parameter_label",
                Select::new(&self.counterfactual_parameter_select)
                    .w(px(Theme::scaled(190.0)))
                    .into_any_element(),
            ))
            .child(field(
                "lance.detective.counterfactual_value_label",
                value_control,
            ))
            .child(beside_inputs(
                if self.counterfactual_operation.is_active() {
                    cancel_button(
                        "detective-cancel-counterfactual",
                        "lance.detective.cancel_counterfactual_button",
                        self.counterfactual_operation.phase() == OperationPhase::CancelRequested,
                        cx.listener(|this, _, _, cx| {
                            this.counterfactual_operation.cancel();
                            cx.notify();
                        }),
                    )
                } else {
                    disabled_because(
                        Button::new("detective-run-counterfactual").primary(),
                        self.original_run
                            .is_none()
                            .then(|| validation_message(&DetectiveValidation::MissingOriginalRun)),
                    )
                    .label(crate::localization::text(
                        "lance.detective.run_counterfactual_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.run_counterfactual(cx)))
                    .into_any_element()
                },
            ))
            .into_any_element();
        let body = if let Some(error) = &self.counterfactual_error {
            self.render_error(error, DetectiveOperation::Counterfactual, cx)
        } else if self.counterfactual_operation.is_active()
            || self.counterfactual_operation.phase() == OperationPhase::Cancelled
        {
            self.render_operation(DetectiveOperation::Counterfactual, cx)
        } else if let Some(counterfactual) = &self.counterfactual_run {
            let left = panel(
                "lance.detective.counterfactual_original_title",
                self.original_grid.as_ref().map_or_else(
                    || self.render_empty("lance.detective.original_results_empty"),
                    |grid| {
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(filling_grid(grid))
                            .into_any_element()
                    },
                ),
            );
            let right = panel(
                "lance.detective.counterfactual_result_title",
                if counterfactual.outcome().observed_hits().is_empty() {
                    self.render_empty("lance.detective.counterfactual_no_hits")
                } else if let Some(grid) = &self.counterfactual_grid {
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(filling_grid(grid))
                        .into_any_element()
                } else {
                    self.render_empty("lance.detective.counterfactual_no_hits")
                },
            );
            let summary = self.counterfactual_summary(counterfactual);
            let panels = div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .child(grid_column(left))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .border_l_1()
                        .border_color(Theme::border())
                        .child(right),
                );
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(summary)
                .child(panels)
                .into_any_element()
        } else {
            self.render_empty("lance.detective.counterfactual_empty")
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(controls)
            .children(original_filter)
            .children(self.validation.as_ref().map(validation_text))
            .child(body)
            .into_any_element()
    }

    /// What the single changed parameter did to the expected record, labeled
    /// as a counterfactual rerun rather than an engine trace.
    fn counterfactual_summary(&self, counterfactual: &SearchRun) -> AnyElement {
        let expected = self.form.expected_id.trim();
        let outcome = match (&self.original_run, expected.is_empty()) {
            (Some(original), false) => crate::localization::format(
                "lance.detective.outcome_summary",
                &[
                    ("record_id", expected),
                    (
                        "outcome",
                        &outcome_change_text(outcome_change(original, counterfactual, expected)),
                    ),
                ],
            ),
            _ => crate::localization::text("lance.detective.outcome_needs_expected_id"),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(6.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.78)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "lance.detective.counterfactual_rerun_label",
                    )),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .child(outcome),
            )
            .children(
                self.counterfactual_filter
                    .as_ref()
                    .map(|(edit, acceptance)| {
                        let (text, status) = filter_acceptance_text(expected, acceptance);
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(Theme::scaled(2.0)))
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .child(crate::localization::format(
                                "lance.detective.filter_edit_summary",
                                &[("original", &edit.original), ("edited", &edit.edited)],
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(Theme::scaled(4.0)))
                                    .text_color(status_color(status))
                                    .child(Icon::new(status_icon(status)).small())
                                    .child(crate::localization::text(status_key(status)))
                                    .child(div().text_color(Theme::text()).child(text)),
                            )
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }
}

fn counterfactual_query_rows(
    query: &CounterfactualQuery,
    cached_search: Option<&str>,
) -> Vec<AnyElement> {
    let mut rows = vec![detail_row(
        "lance.detective.counterfactual_kind_label",
        crate::localization::text(counterfactual_kind_key(query.kind)),
    )];
    if let Some(sql) = &query.sql {
        rows.push(detail_row(
            "lance.detective.counterfactual_sql_label",
            sql.clone(),
        ));
    }
    if let Some(search) = cached_search {
        rows.push(detail_row(
            "lance.detective.counterfactual_search_label",
            search.to_owned(),
        ));
    }
    rows
}

/// A stage's check count, singular for one check.
fn group_count_text(expanded: bool, count: usize) -> String {
    let count_text = crate::localization::count(count);
    match (expanded, count == 1) {
        (true, true) => crate::localization::text("lance.detective.group_expanded_one"),
        (false, true) => crate::localization::text("lance.detective.group_collapsed_one"),
        (true, false) => {
            crate::localization::format("lance.detective.group_expanded", &[("count", &count_text)])
        }
        (false, false) => crate::localization::format(
            "lance.detective.group_collapsed",
            &[("count", &count_text)],
        ),
    }
}

/// The evidence pane's opening sentence: what the selected check says about
/// the miss, continuing the verdict above it.
pub(super) fn evidence_lead(status: EvidenceStatus, check: &str) -> String {
    crate::localization::format(
        match status {
            EvidenceStatus::Verified => "lance.detective.evidence_lead_verified",
            EvidenceStatus::Suspected => "lance.detective.evidence_lead_suspected",
            EvidenceStatus::NotAvailable => "lance.detective.evidence_lead_not_available",
            EvidenceStatus::NotRun => "lance.detective.evidence_lead_not_run",
        },
        &[("check", check)],
    )
}

#[cfg(test)]
mod count_text_tests {
    use super::group_count_text;

    #[test]
    fn one_check_reads_singular() {
        assert_eq!(group_count_text(false, 1), "1 check hidden");
        assert_eq!(group_count_text(true, 1), "1 check shown");
        assert_eq!(group_count_text(false, 3), "3 checks hidden");
        assert_eq!(group_count_text(true, 0), "0 checks shown");
    }

    #[test]
    fn the_evidence_lead_names_the_check_in_its_sentence() {
        let lead = super::evidence_lead(super::EvidenceStatus::Verified, "Exact-search rank");
        assert!(lead.starts_with("Exact-search rank"), "{lead}");
        assert!(!lead.contains('{'), "{lead}");
    }
}
