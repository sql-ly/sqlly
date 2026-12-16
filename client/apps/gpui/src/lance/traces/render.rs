//! Toolbar, status lines, the stage-by-stage panes and their grids.

use crate::lance::view_support::DisabledEdge as _;
use sqlly_retrieval::{DropReason, FindingBasis, TraceAnalysis, TraceFindingKind, TraceStage};

use super::model::{
    LaneCell, LineageRow, StageCell, TraceVerdict, finding_counts, findings_at_stage, focus_row,
    has_kind, judged_query_possible, lane_cells, lineage_rows, rows_at_stage, stage_cell,
    stage_summaries, trace_verdict,
};
use super::text::{
    cell_text, error_line_text, fate_text, stage_record_text, status_line_text, trace_basis_key,
    trace_drop_reason_key, trace_finding_key, trace_stage_key,
};
use super::*;
use crate::lance::view_support::{
    HEADER_SLOT_HEIGHT, VerdictTone, disclosure_toggle, header_slot, tab_bar_status_slot,
    verdict_line,
};

impl TraceInspectorView {
    pub(super) fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let redacted = self.library.as_ref().is_none_or(|library| library.redacted);
        let mut bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            // Children sit in even-height slots, top-aligned, so a status
            // line that wraps cannot put the buttons on a half point.
            .items_start()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex_1()
                    .min_h(px(HEADER_SLOT_HEIGHT))
                    .flex()
                    .items_center()
                    .text_size(px(Theme::font_size()))
                    .child(crate::localization::text("lance.traces.title")),
            )
            // Status sits in the bar, like the other tools' tab-bar status:
            // the bar already has height, so a message never moves the list.
            .children(
                self.status_lines()
                    .into_iter()
                    .next()
                    .map(|line| tab_bar_status_slot(HEADER_SLOT_HEIGHT, [line])),
            )
            .child(header_slot(
                HEADER_SLOT_HEIGHT,
                Button::new("traces-import")
                    // Filled only before anything is imported; afterwards
                    // Open in Retrieval Detective is the next step.
                    .when(self.library.is_none(), |button| button.primary())
                    .disabled_edged(busy)
                    .tooltip(crate::localization::text(
                        "lance.traces.format_hint_tooltip",
                    ))
                    .label(crate::localization::text("lance.traces.import_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))),
            ))
            .child(header_slot(
                HEADER_SLOT_HEIGHT,
                Checkbox::new("traces-redacted")
                    .label(crate::localization::text("lance.traces.redact_label"))
                    .checked(redacted)
                    .disabled(self.library.is_none())
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_redacted(*checked, cx);
                    })),
            ));
        if busy {
            bar = bar.child(header_slot(
                HEADER_SLOT_HEIGHT,
                Button::new("traces-cancel")
                    .disabled_edged(
                        self.import_operation.phase() == OperationPhase::CancelRequested
                            || self.export_operation.phase() == OperationPhase::CancelRequested,
                    )
                    .label(crate::localization::text("lance.traces.cancel_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_active_operation(cx);
                    })),
            ));
        }
        bar.into_any_element()
    }

    fn status_lines(&self) -> Vec<AnyElement> {
        let mut lines = Vec::new();
        if let Some(error) = &self.error {
            lines.push(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .child(error_text(error_line_text(error.key, &error.detail)))
                    .into_any_element(),
            );
        }
        if self.import_operation.is_active() {
            lines.push(status_line("lance.traces.importing", Theme::info()));
        }
        if self.export_operation.is_active() {
            lines.push(status_line("lance.traces.exporting", Theme::info()));
        }
        if let Some(status) = &self.status {
            lines.push(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .text_color(Theme::success())
                    .child(status_line_text(status))
                    .into_any_element(),
            );
        }
        lines
    }

    /// A rejected import: the parser's own message, behind a disclosure,
    /// under the plain sentence the header shows.
    pub(super) fn render_import_detail(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let error = self
            .error
            .as_ref()
            .filter(|error| error.key == "lance.traces.import_failed")?;
        let mut pane =
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(4.0)))
                .child(disclosure_toggle(
                    "traces-import-detail",
                    "lance.traces.import_detail_toggle",
                    self.import_detail_open,
                    cx.listener(|this, _, _, cx| {
                        this.import_detail_open = !this.import_detail_open;
                        cx.notify();
                    }),
                ));
        if self.import_detail_open {
            pane = pane.child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(error.detail.clone()),
            );
        }
        Some(pane.into_any_element())
    }

    pub(super) fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(library) = &self.library else {
            return div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(6.0)))
                .child(empty_text("lance.traces.empty"))
                .child(note_text("lance.traces.format_hint"))
                .child(note_text("lance.traces.empty_privacy_note"))
                .into_any_element();
        };
        if library.entries.is_empty() {
            return empty_text("lance.traces.list_empty");
        }
        // The answer for the selected trace first, then where along the
        // pipeline its expected chunk went, then the chunks of the stage
        // picked on the strip. The full evidence sits under Details.
        let mut body = div().flex().flex_col().gap(px(Theme::scaled(10.0)));
        let several = library.entries.len() > 1;
        let list = crate::lance::view_support::sized_grid_pane(
            "lance.traces.list_label",
            self.list_grid.as_ref(),
            "lance.traces.no_traces",
            170.0,
            cx,
        );
        let Some(entry) = library.selected() else {
            return body
                .child(note_text("lance.traces.privacy_note"))
                .child(list)
                .into_any_element();
        };
        let analysis = &entry.analysis;
        let rows = lineage_rows(analysis);
        body = body
            .child(render_trace_verdict(&rows))
            .child(render_pipeline(analysis, &rows, self.detail_stage, cx))
            .child(self.render_stage_detail(analysis, cx));
        // With several traces the list is how the user picks one, so it
        // stays out; a single trace's row only restates the verdict.
        let mut list = Some(list);
        if several {
            body = body.children(list.take());
        }
        body = body.child(disclosure_toggle(
            "traces-details",
            "lance.traces.details_toggle",
            self.details_open,
            cx.listener(|this, _, _, cx| {
                this.details_open = !this.details_open;
                cx.notify();
            }),
        ));
        if self.details_open {
            let (recorded, inferred) = finding_counts(analysis);
            body = body
                .child(note_text("lance.traces.privacy_note"))
                .children(list.take())
                .child(note(crate::localization::format(
                    "lance.traces.findings_summary",
                    &[
                        ("recorded", &recorded.to_string()),
                        ("inferred", &inferred.to_string()),
                    ],
                )))
                .child(note_text("lance.traces.cited_note"))
                .child(crate::lance::view_support::sized_grid_pane(
                    "lance.traces.stages_label",
                    self.stage_grid.as_ref(),
                    "lance.traces.no_stages",
                    150.0,
                    cx,
                ))
                .child(crate::lance::view_support::sized_grid_pane(
                    "lance.traces.lineage_label",
                    self.lineage_grid.as_ref(),
                    "lance.traces.no_chunks",
                    220.0,
                    cx,
                ))
                .child(crate::lance::view_support::sized_grid_pane(
                    "lance.traces.findings_label",
                    self.findings_grid.as_ref(),
                    "lance.traces.no_findings",
                    160.0,
                    cx,
                ));
        }
        if has_kind(analysis, TraceFindingKind::VersionMismatch) {
            body = body.child(warning_text(crate::localization::text(
                "lance.traces.version_warning",
            )));
        }
        let trace = library.display_trace(entry);
        let suite_ready = judged_query_possible(&trace);
        body = body
            .child(section_label("lance.traces.export_label"))
            .child(self.render_exports(suite_ready, cx));
        if !suite_ready {
            body = body.child(note_text("lance.traces.suite_requirements"));
        }
        // A trace that names no expected chunk already says there is no
        // miss to explain; "every expected chunk reached the model" would
        // contradict it.
        let no_expectation = matches!(trace_verdict(&rows), TraceVerdict::NoExpectation { .. });
        if no_expectation && self.detective_seeds().is_empty() {
            return body.into_any_element();
        }
        body.child(self.render_detective(cx)).into_any_element()
    }

    /// The chunks the selected stage kept or dropped, with the findings
    /// about that stage under them.
    fn render_stage_detail(&self, analysis: &TraceAnalysis, cx: &App) -> AnyElement {
        let stage = self.detail_stage;
        let stage_name = crate::localization::text(trace_stage_key(stage));
        let traced = analysis
            .stages
            .get(&stage)
            .is_some_and(|record| record.is_traced());
        let mut pane = div().flex().flex_col().gap(px(Theme::scaled(6.0)));
        if !traced {
            return pane
                .child(note(crate::localization::format(
                    "lance.traces.stage_not_traced_note",
                    &[("stage", stage_name.as_str())],
                )))
                .into_any_element();
        }
        pane = pane.child(match &self.stage_detail_grid {
            Some(grid) => div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(4.0)))
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(
                    crate::localization::format(
                        "lance.traces.stage_detail_label",
                        &[("stage", stage_name.as_str())],
                    ),
                ))
                .child(crate::lance::view_support::rows_sized_grid(grid, cx))
                .into_any_element(),
            None => note(crate::localization::format(
                "lance.traces.stage_no_chunks",
                &[("stage", stage_name.as_str())],
            )),
        });
        // One finding line at most: what the trace recorded wins over what
        // SQLLY inferred, and every finding is listed under Details.
        let mut findings = findings_at_stage(analysis, stage);
        findings.sort_by_key(|finding| finding.basis != FindingBasis::Recorded);
        if let Some(finding) = findings.first() {
            pane = pane.child(warning_text(crate::localization::format(
                "lance.traces.stage_finding_line",
                &[
                    (
                        "finding",
                        crate::localization::text(trace_finding_key(finding.kind)),
                    ),
                    (
                        "basis",
                        crate::localization::text(trace_basis_key(finding.basis)),
                    ),
                    ("detail", super::text::trace_finding_detail(finding)),
                ],
            )));
        }
        pane.into_any_element()
    }

    fn render_exports(&self, suite_ready: bool, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(Theme::scaled(8.0)))
            .child(
                Button::new("traces-export-repro")
                    .disabled_edged(busy)
                    .label(crate::localization::text(
                        "lance.traces.export_repro_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.export_repro(cx))),
            )
            .child(
                Button::new("traces-export-suite")
                    .disabled_edged(busy || !suite_ready)
                    .label(crate::localization::text(
                        "lance.traces.export_suite_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.export_suite(cx))),
            )
            .child(
                Button::new("traces-copy-id")
                    .label(crate::localization::text("lance.traces.copy_id_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.copy_trace_id(cx))),
            )
            .into_any_element()
    }

    fn render_detective(&self, cx: &mut Context<Self>) -> AnyElement {
        let seeds = self.detective_seeds();
        let mut pane = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(section_label("lance.traces.detective_label"));
        let Some(seed) = seeds.get(self.seed_index.min(seeds.len().saturating_sub(1))) else {
            return pane
                .child(note_text("lance.traces.no_seeds"))
                .into_any_element();
        };
        pane = pane
            .child(note(crate::localization::format(
                "lance.traces.seed_target",
                &[
                    ("chunk", &seed.target.to_string()),
                    ("index", &(self.seed_index + 1).to_string()),
                    ("count", &crate::localization::count(seeds.len())),
                ],
            )))
            .child(disclosure_toggle(
                "traces-detective-about",
                "lance.traces.detective_about_toggle",
                self.detective_about_open,
                cx.listener(|this, _, _, cx| {
                    this.detective_about_open = !this.detective_about_open;
                    cx.notify();
                }),
            ))
            .when(self.detective_about_open, |pane| {
                pane.child(note_text("lance.traces.detective_note"))
            })
            .child(match self.trace_vector_dimensions() {
                // The trace recorded its query vector: it goes across as is.
                Some(dimensions) => note(crate::localization::format(
                    "lance.traces.vector_from_trace",
                    &[("dimensions", &dimensions.to_string())],
                )),
                None => field(
                    "lance.traces.vector_label",
                    Input::new(&self.vector_input).into_any_element(),
                ),
            });
        if seed.recorded_retrieval.is_none() {
            pane = pane.child(warning_text(crate::localization::text(
                "lance.traces.no_recorded_retrieval",
            )));
        }
        pane.child(
            div()
                .flex()
                .flex_row()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Button::new("traces-open-detective")
                        .primary()
                        .disabled_edged(seed.recorded_retrieval.is_none())
                        .label(crate::localization::text(
                            "lance.traces.open_detective_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.open_in_detective(cx))),
                )
                .child(
                    Button::new("traces-copy-chunk")
                        .label(crate::localization::text("lance.traces.copy_chunk_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.copy_seed_target(cx))),
                )
                .child(
                    Button::new("traces-next-seed")
                        .disabled_edged(seeds.len() < 2)
                        .label(crate::localization::text("lance.traces.next_seed_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.cycle_seed(cx))),
                ),
        )
        .into_any_element()
    }
}

fn grid(
    columns: Vec<sqlly_core::ResultColumn>,
    rows: Vec<Vec<CellValue>>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

fn string(text: impl Into<String>) -> CellValue {
    CellValue::String(text.into())
}

pub(super) fn trace_list_grid(
    library: &TraceLibrary,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.traces.trace_id_column", "Utf8"),
        column("lance.traces.captured_column", "Utf8"),
        column("lance.traces.query_column", "Utf8"),
        column("lance.traces.dataset_column", "Utf8"),
        column("lance.traces.failing_column", "Utf8"),
        column("lance.traces.findings_column", "Int64"),
    ];
    let rows = library
        .entries
        .iter()
        .map(|entry| {
            let trace = library.display_trace(entry);
            let query = match (&trace.query.text, &trace.query.text_sha256) {
                (Some(text), _) => text.clone(),
                (None, Some(hash)) => crate::localization::format(
                    "lance.traces.query_fingerprint",
                    &[("hash", &hash[..hash.len().min(12)])],
                ),
                (None, None) => String::new(),
            };
            let dataset = trace.dataset.as_ref().map_or_else(
                || crate::localization::text("lance.traces.dataset_not_recorded"),
                |dataset| match dataset.version {
                    Some(version) => format!("{} @ v{version}", dataset.table),
                    None => dataset.table.clone(),
                },
            );
            // The column follows expected chunks only; a trace without one
            // says so instead of "none", which read as nothing being lost
            // while its other chunks show drops.
            let names_expected = entry.analysis.lineage.iter().any(|chunk| chunk.expected);
            let failing = match entry.analysis.failing_stage() {
                Some(stage) => crate::localization::text(trace_stage_key(stage)),
                None if names_expected => crate::localization::text("lance.traces.failing_none"),
                None => crate::localization::text("lance.traces.failing_no_expectation"),
            };
            vec![
                string(trace.trace_id.to_string()),
                trace.captured_at.map_or_else(
                    || {
                        string(crate::localization::text(
                            "lance.traces.captured_not_recorded",
                        ))
                    },
                    |at| string(at.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
                ),
                string(query),
                string(dataset),
                string(failing),
                CellValue::I64(entry.analysis.findings.len() as i64),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn stage_grid(
    analysis: &sqlly_retrieval::TraceAnalysis,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.traces.stage_column", "Utf8"),
        column("lance.traces.recorded_column", "Utf8"),
        column("lance.traces.failing_marker_column", "Utf8"),
    ];
    let rows = stage_summaries(analysis)
        .into_iter()
        .map(|summary| {
            vec![
                string(crate::localization::text(trace_stage_key(summary.stage))),
                string(stage_record_text(summary.record)),
                string(if summary.failing {
                    crate::localization::text("lance.traces.failing_marker")
                } else {
                    String::new()
                }),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn lineage_grid(
    analysis: &sqlly_retrieval::TraceAnalysis,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let rows = lineage_rows(analysis);
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.traces.chunk_column", "Utf8"),
        column("lance.traces.expected_column", "Utf8"),
        column("lance.traces.retrieved_column", "Utf8"),
        column("lance.traces.reranked_column", "Utf8"),
        column("lance.traces.sent_column", "Utf8"),
        column("lance.traces.cited_column", "Utf8"),
        column("lance.traces.fate_column", "Utf8"),
        column("lance.traces.drop_column", "Utf8"),
    ];
    let rows = rows
        .into_iter()
        .map(|row| {
            let reason_missing = row.drop_reason_missing();
            vec![
                string(row.chunk_id),
                string(if row.expected {
                    crate::localization::text("lance.traces.expected_yes")
                } else {
                    String::new()
                }),
                string(cell_text(&row.retrieved)),
                string(cell_text(&row.reranked)),
                string(cell_text(&row.sent)),
                string(cell_text(&row.cited)),
                string(fate_text(row.fate)),
                string(match row.drop_reason {
                    Some(reason) => crate::localization::text(trace_drop_reason_key(reason)),
                    None if reason_missing => {
                        crate::localization::text("lance.traces.drop_reason_not_recorded")
                    }
                    None => String::new(),
                }),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

/// One stage's chunks (see [`rows_at_stage`]): what the stage recorded for
/// each and how the chunk ended up.
pub(super) fn stage_detail_grid(
    analysis: &sqlly_retrieval::TraceAnalysis,
    stage: TraceStage,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let rows = lineage_rows(analysis);
    let rows = rows_at_stage(&rows, stage);
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.traces.stage_chunk_column", "Utf8"),
        column("lance.traces.stage_expected_column", "Utf8"),
        column("lance.traces.stage_cell_column", "Utf8"),
        column("lance.traces.stage_fate_column", "Utf8"),
        column("lance.traces.stage_drop_column", "Utf8"),
    ];
    let rows = rows
        .into_iter()
        .map(|row| {
            let cell = stage_cell(row, stage);
            vec![
                string(row.chunk_id.clone()),
                string(if row.expected {
                    crate::localization::text("lance.traces.expected_yes")
                } else {
                    String::new()
                }),
                string(match cell {
                    StageCell::Absent => lost_caption(stage),
                    _ => cell_text(cell),
                }),
                string(fate_text(row.fate)),
                string(match row.drop_reason {
                    Some(reason) => crate::localization::text(trace_drop_reason_key(reason)),
                    None if row.drop_reason_missing() => {
                        crate::localization::text("lance.traces.drop_reason_not_recorded")
                    }
                    None => String::new(),
                }),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn findings_grid(
    analysis: &sqlly_retrieval::TraceAnalysis,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if analysis.findings.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.traces.finding_column", "Utf8"),
        column("lance.traces.basis_column", "Utf8"),
        column("lance.traces.finding_stage_column", "Utf8"),
        column("lance.traces.finding_chunk_column", "Utf8"),
        column("lance.traces.detail_column", "Utf8"),
    ];
    let rows = analysis
        .findings
        .iter()
        .map(|finding| {
            vec![
                string(crate::localization::text(trace_finding_key(finding.kind))),
                string(crate::localization::text(trace_basis_key(finding.basis))),
                string(finding.stage.map_or_else(String::new, |stage| {
                    crate::localization::text(trace_stage_key(stage))
                })),
                string(
                    finding
                        .chunk_id
                        .as_ref()
                        .map_or_else(String::new, |id| id.to_string()),
                ),
                string(super::text::trace_finding_detail(finding)),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

/// The selected trace's verdict sentence (see [`trace_verdict`]).
fn render_trace_verdict(rows: &[LineageRow]) -> AnyElement {
    let stage_text = |stage| crate::localization::text(trace_stage_key(stage));
    let reason_text = |reason: Option<DropReason>| match reason {
        Some(reason) => crate::localization::text(trace_drop_reason_key(reason)),
        None => crate::localization::text("lance.traces.drop_reason_not_recorded"),
    };
    match trace_verdict(rows) {
        TraceVerdict::Lost {
            chunk,
            rank: Some(rank),
            stage,
            reason,
        } => verdict_line(
            crate::localization::format(
                "lance.traces.verdict_lost_ranked",
                &[
                    ("chunk", chunk),
                    ("rank", rank.to_string()),
                    ("stage", stage_text(stage)),
                    ("reason", reason_text(reason)),
                ],
            ),
            VerdictTone::Warning,
        ),
        TraceVerdict::Lost {
            chunk,
            rank: None,
            stage,
            reason,
        } => verdict_line(
            crate::localization::format(
                "lance.traces.verdict_lost",
                &[
                    ("chunk", chunk),
                    ("stage", stage_text(stage)),
                    ("reason", reason_text(reason)),
                ],
            ),
            VerdictTone::Warning,
        ),
        TraceVerdict::NotRetrieved { chunk } => verdict_line(
            crate::localization::format("lance.traces.verdict_not_retrieved", &[("chunk", chunk)]),
            VerdictTone::Warning,
        ),
        TraceVerdict::Delivered { expected, cited } => verdict_line(
            crate::localization::format(
                "lance.traces.verdict_delivered",
                &[("expected", expected), ("cited", cited)],
            ),
            VerdictTone::Good,
        ),
        TraceVerdict::NoExpectation { retrieved } => verdict_line(
            crate::localization::format(
                "lance.traces.verdict_no_expectation",
                &[("retrieved", retrieved)],
            ),
            VerdictTone::Neutral,
        ),
    }
}

/// Where a chunk's path ends: retrieval never returned it ("not
/// retrieved"); a later stage dropped it ("dropped here").
fn lost_caption(stage: TraceStage) -> String {
    crate::localization::text(if stage == TraceStage::Retrieval {
        "lance.traces.lane_not_retrieved"
    } else {
        "lance.traces.lane_dropped_here"
    })
}

/// Retrieval → rerank → context → answer as four steps, each with what the
/// stage recorded, and the followed expected chunk drawn as a lane that
/// runs while the chunk is kept and ends at the stage that dropped it.
fn render_pipeline(
    analysis: &TraceAnalysis,
    rows: &[LineageRow],
    selected: TraceStage,
    cx: &mut Context<TraceInspectorView>,
) -> AnyElement {
    let summaries = stage_summaries(analysis);
    let focus = focus_row(rows);
    let lane = focus.map(lane_cells);
    let bar_height = px(Theme::scaled(4.0));
    let mut strip = div()
        .flex()
        .flex_row()
        .px(px(Theme::scaled(6.0)))
        .gap(px(Theme::scaled(2.0)));
    for (index, summary) in summaries.iter().enumerate() {
        let cell = lane.as_ref().map(|lane| lane[index].clone());
        let (bar, caption, caption_color) = match &cell {
            Some(LaneCell::Kept(stage_cell)) => (
                div().h(bar_height).w_full().bg(Theme::accent()),
                cell_text(stage_cell),
                Theme::text(),
            ),
            Some(LaneCell::Lost) => (
                div()
                    .h(bar_height)
                    .w(px(Theme::scaled(10.0)))
                    .bg(Theme::warning()),
                lost_caption(summary.stage),
                Theme::warning(),
            ),
            Some(LaneCell::Absent) => (
                div().h(px(1.0)).w_full().bg(Theme::border()),
                crate::localization::text("lance.traces.cell_absent"),
                Theme::text_dim(),
            ),
            Some(LaneCell::NotTraced) | None => (
                div().h(px(1.0)).w_full().bg(Theme::border()),
                if cell.is_some() {
                    crate::localization::text("lance.traces.cell_not_traced")
                } else {
                    String::new()
                },
                Theme::text_dim(),
            ),
        };
        let stage = summary.stage;
        let open = stage == selected;
        // Each stage is a button: it lists that stage's chunks below.
        strip = strip.child(
            div()
                .id(("traces-stage", index))
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(Theme::scaled(3.0)))
                .px(px(Theme::scaled(6.0)))
                .py(px(Theme::scaled(4.0)))
                .rounded(px(Theme::scaled(6.0)))
                .cursor_pointer()
                .map(|item| {
                    if open {
                        item.bg(Theme::selection_fill())
                    } else {
                        item.hover(|style| style.bg(Theme::row_hover()))
                    }
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_detail_stage(stage, cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(Theme::scaled(6.0)))
                        .items_baseline()
                        .child(
                            div()
                                .font_weight(if open {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::MEDIUM
                                })
                                .child(crate::localization::text(trace_stage_key(summary.stage))),
                        )
                        .child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.85)))
                                .text_color(Theme::text_dim())
                                .child(stage_record_text(summary.record)),
                        ),
                )
                .child(div().h(bar_height).flex().items_center().child(bar))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(caption_color)
                        .child(caption),
                ),
        );
    }
    let mut caption = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(Theme::scaled(12.0)))
        .px(px(Theme::scaled(12.0)))
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim());
    if let Some(row) = focus {
        caption = caption.child(crate::localization::format(
            "lance.traces.lane_caption",
            &[("chunk", row.chunk_id.as_str())],
        ));
    }
    let pane = div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(4.0)))
        .child(caption.child(crate::localization::text("lance.traces.stage_pick_hint")));
    pane.child(strip).into_any_element()
}
