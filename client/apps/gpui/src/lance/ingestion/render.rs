//! The lab's toolbar, pipeline graph, status lines and form sections.

use crate::lance::view_support::DisabledEdge as _;
use sqlly_services::ingestion::{ProviderKind, TargetIsolation};

use super::model::{
    IndexChoice, IngestVerdict, ResumeState, RunFacts, SourceKind, StageInputs, StageStatus,
    budget_state, fields_named_by_error, ingest_verdict, reserved_stage_statuses, resume_state,
    snapshot_time_text, source_display_name, stage_statuses,
};
use super::operations::ExportPart;
use super::steps::{
    LabStep, StepFacts, StepInput, StepState, step_for_draft_error, step_for_stage, step_states,
    unfinished_plan_step,
};
use super::text::{
    budget_text, draft_error_text, error_line_text, field_key, stage_key, stage_status_key,
    status_line_text,
};
use super::*;
use crate::lance::view_support::WholePointSize as _;
use crate::lance::view_support::{
    VerdictTone, danger_style, disabled_because, disabled_edge, ghost_disabled_because,
    verdict_line,
};
use gpui_component::IconName;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};

/// A problem in the line under the steps, sized like the verdict sentence
/// it replaces (same text size and vertical padding).
fn problem_line(text: String, color: gpui::Hsla) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(PROBLEM_LINE_PADDING)))
        .text_size(px(Theme::font_size()))
        .text_color(color)
        .child(text)
        .into_any_element()
}

/// Matches the verdict row's vertical padding.
const PROBLEM_LINE_PADDING: f32 = 6.0;

/// The checkbox that allows a run to use the network.
fn approve_network_checkbox(id: &'static str) -> Checkbox {
    Checkbox::new(id).label(crate::localization::text(
        "lance.ingestion.approve_network_label",
    ))
}

pub(super) fn row() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(px(Theme::scaled(10.0)))
}

/// One step's form. The step strip names the open step, so the page has
/// no heading of its own.
fn page() -> gpui::Div {
    div().flex().flex_col().gap(px(Theme::scaled(8.0)))
}

/// Text size of the line kept under every field for its error.
const FIELD_ERROR_RATIO: f32 = 0.8;

/// The line kept under every field (and beside-field button) for the
/// field's error. It is always there, so an error appearing or clearing
/// never moves the form; the text is positioned inside it so a long
/// message never widens the field.
pub(super) fn error_slot(error: Option<String>) -> AnyElement {
    let size = Theme::font_size_ratio(FIELD_ERROR_RATIO);
    let line = (size * 1.4).round();
    div()
        .relative()
        .flex_shrink_0()
        .h(px(line + Theme::scaled(2.0)))
        .children(error.map(|text| {
            div()
                .absolute()
                .top(px(Theme::scaled(2.0)))
                .left_0()
                .whitespace_nowrap()
                .text_size(px(size))
                .line_height(px(line))
                .text_color(Theme::warning())
                .child(text)
        }))
        .into_any_element()
}

/// `control` (a button or checkbox sharing a row with fields) with the
/// same empty error line under it, so it stays level with its neighbours.
pub(super) fn slotted(control: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .child(control)
        .child(error_slot(None))
        .into_any_element()
}

/// A header button: normal height, level with the other panels' header
/// actions and the 30 px controls below them.
fn header_button(id: &'static str, key: &'static str, disabled: bool) -> Button {
    Button::new(id)
        .disabled_edged(disabled)
        .label(crate::localization::text(key))
}

/// A button beside an input (a file or folder picker): the inputs' 30 px
/// height, so the pair reads as one control.
pub(super) fn field_button(id: &'static str, key: &'static str, disabled: bool) -> Button {
    Button::new(id)
        .outline()
        .disabled_edged(disabled)
        .label(crate::localization::text(key))
}

/// A step action (Preview source, Compare, Plan, Run and write, History,
/// Export): normal height, like the fields it sits among.
pub(super) fn step_button(id: &'static str, key: &'static str, disabled: bool) -> Button {
    Button::new(id)
        .disabled_edged(disabled)
        .label(crate::localization::text(key))
}

/// Why "Run and write" cannot run yet, in the order the user fixes it:
/// a writable connection first, then a dry run, then the write approval,
/// then the production one. `None` while a run is busy (its own status says
/// so) or when it can run.
pub(super) fn write_blocker(
    busy: bool,
    profile_writable: bool,
    planned: bool,
    target_approved: bool,
    production_unapproved: bool,
) -> Option<&'static str> {
    if busy {
        None
    } else if !profile_writable {
        Some("lance.management.gate_profile_read_only")
    } else if !planned {
        Some("lance.ingestion.plan_first_note")
    } else if !target_approved {
        Some("lance.ingestion.write_needs_approval")
    } else if production_unapproved {
        Some("lance.ingestion.write_needs_production_approval")
    } else {
        None
    }
}

impl IngestionLabView {
    pub(super) fn input_field(&self, field: DraftField) -> AnyElement {
        self.input_field_with_suffix(field, None)
    }

    /// [`Self::input_field`] with an element inside the input's right end
    /// (the column picker's chevron), so it reads as part of the field.
    fn input_field_with_suffix(&self, field: DraftField, suffix: Option<AnyElement>) -> AnyElement {
        let control = match self.inputs.get(&field) {
            Some(input) => div()
                .min_w(px(Theme::scaled(160.0)))
                .child(match suffix {
                    Some(suffix) => Input::new(input).suffix(suffix),
                    None => Input::new(input),
                })
                .into_any_element(),
            None => div().into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .child(self.labelled_field(field, control))
            .child(error_slot(self.field_error(field)))
            .into_any_element()
    }

    /// The draft error's text when it is about `field`.
    pub(super) fn field_error(&self, field: DraftField) -> Option<String> {
        self.draft_error
            .as_ref()
            .filter(|error| error.field() == Some(field))
            .map(draft_error_text)
    }

    /// The field with its label; when the last source error names columns
    /// this field lists, the label says which, on the same line (so the
    /// form does not move) and in the error colour.
    fn labelled_field(&self, field: DraftField, control: AnyElement) -> AnyElement {
        let missing: Vec<String> = self
            .error
            .as_ref()
            .filter(|error| error.stage == Some(PipelineStage::Source))
            .map(|error| fields_named_by_error(&self.draft, &error.detail))
            .unwrap_or_default()
            .into_iter()
            .filter(|(named, _)| *named == field)
            .map(|(_, column)| column)
            .collect();
        if missing.is_empty() {
            return super::field(field_key(field), control);
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(Theme::scaled(6.0)))
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(crate::localization::text(field_key(field))),
                    )
                    .child(
                        div()
                            .text_color(Theme::error())
                            .child(crate::localization::format(
                                "lance.ingestion.column_not_in_source",
                                &[("columns", missing.join(", "))],
                            )),
                    ),
            )
            .child(control)
            .into_any_element()
    }

    /// A column field: the typed input plus a picker listing the previewed
    /// source's columns (a list field toggles the picked column, a single
    /// one takes it). Before a preview the picker says why it is empty.
    pub(super) fn column_field(&self, field: DraftField, cx: &mut Context<Self>) -> AnyElement {
        let Some(list) = field.column_picker() else {
            return self.input_field(field);
        };
        let picker = Button::new(("ingest-pick-column", field as usize))
            .ghost()
            .xsmall_icon_whole()
            .icon(IconName::ChevronDown);
        let picker = if self.source_columns.is_empty() {
            ghost_disabled_because(
                picker,
                Some(crate::localization::text(
                    "lance.ingestion.pick_column_needs_preview",
                )),
            )
            .into_any_element()
        } else {
            let columns = self.source_columns.clone();
            let chosen = self.draft.list(field);
            let this = cx.entity().downgrade();
            picker
                .tooltip(crate::localization::text(
                    "lance.ingestion.pick_column_tooltip",
                ))
                .dropdown_menu(move |mut menu, _, _| {
                    for column in &columns {
                        let this = this.clone();
                        let name = column.clone();
                        menu = menu.item(
                            PopupMenuItem::new(column.clone())
                                .checked(chosen.contains(column))
                                .on_click(move |_, _, app| {
                                    let _ = this.update(app, |this, cx| {
                                        let value = super::model::pick_column(
                                            this.draft.get(field),
                                            &name,
                                            list,
                                        );
                                        this.pending_values.push((field, value));
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                })
                .into_any_element()
        };
        self.input_field_with_suffix(field, Some(picker))
    }

    pub(super) fn select_field(
        &self,
        key: &'static str,
        select: &Entity<SelectState<Vec<String>>>,
        disabled: bool,
    ) -> AnyElement {
        slotted(field(
            key,
            div()
                .min_w(px(Theme::scaled(180.0)))
                .child(Select::new(select).disabled(disabled))
                .into_any_element(),
        ))
    }

    pub(super) fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let mut bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex_1()
                    .text_size(px(Theme::font_size()))
                    .child(crate::localization::text("lance.ingestion.title")),
            )
            .child(
                header_button("ingest-refresh", "lance.ingestion.refresh_button", busy)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );
        if busy {
            let requested = [
                &self.ops.preview,
                &self.ops.chunks,
                &self.ops.pipeline,
                &self.ops.history,
                &self.ops.export,
                &self.ops.metadata,
                &self.ops.join,
            ]
            .iter()
            .any(|operation| operation.phase() == OperationPhase::CancelRequested);
            bar = bar.child(
                header_button("ingest-cancel", "lance.ingestion.cancel_button", requested)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_active_operation(cx);
                    })),
            );
        }
        bar.into_any_element()
    }

    /// What the step strip knows about the lab's progress.
    fn step_facts(&self) -> StepFacts {
        StepFacts {
            source_previewed: self.snapshot.is_some(),
            chunks_compared: !self.previews.is_empty(),
            planned: self.plan.is_some(),
            run: self.run.as_ref().map(|run| run.status),
            export_built: self.export.is_some(),
            bridge_used: self.join.is_some() || !self.metadata_hits.is_empty(),
            needs_input: self.draft_error.as_ref().and_then(step_for_draft_error),
            failed: self.failed_at.map(step_for_stage),
            inputs: LabStep::ALL
                .map(|step| StepInput::from_check(self.draft.check_step_fields(step))),
        }
    }

    /// The step strip: the lab's navigation. One numbered step per form
    /// page, each naming its state in words (done, needs input, error), so
    /// color is never the only signal. No connectors, so a narrow window
    /// that wraps the strip never leaves one dangling.
    pub(super) fn render_graph(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut strip = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(4.0)))
            .px(px(Theme::scaled(8.0)))
            .py(px(Theme::scaled(6.0)));
        for (step, state) in step_states(self.step_facts()) {
            strip = strip.child(self.render_step(step, state, cx));
        }
        // A failure gets its own row under the steps: a long message in the
        // step row's end slot spilled over the last steps' labels.
        div()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(Theme::border())
            .child(strip.child(self.render_status()))
            // Always one line under the steps (a problem, else the verdict),
            // so an error appearing or clearing never moves the form.
            .child(div().pb(px(Theme::scaled(4.0))).child(
                self.problem_lines().into_iter().next().unwrap_or_else(|| {
                    crate::lance::view_support::verdict_inset(self.render_verdict())
                }),
            ))
            .into_any_element()
    }

    fn render_step(&self, step: LabStep, state: StepState, cx: &mut Context<Self>) -> AnyElement {
        let open = self.step == step;
        let color = match state {
            StepState::Done => Theme::success(),
            StepState::NeedsInput => Theme::warning(),
            StepState::Error => Theme::error(),
            StepState::ToDo | StepState::Optional => Theme::text_dim(),
        };
        let marker = div()
            .size(px(Theme::scaled(18.0)))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border_1()
            .border_color(color)
            .text_size(px(Theme::font_size_ratio(0.72)))
            .text_color(color)
            .when(state == StepState::Done, |marker| {
                marker.bg(color.opacity(0.15))
            })
            .child((step.index() + 1).to_string());
        div()
            .id(("ingest-step", step.index()))
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(8.0)))
            .py(px(Theme::scaled(3.0)))
            .rounded(px(Theme::scaled(6.0)))
            .cursor_pointer()
            .map(|item| {
                if open {
                    item.bg(Theme::selection_fill())
                } else {
                    item.hover(|style| style.bg(Theme::row_hover()))
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| this.open_step(step, cx)))
            .child(marker)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(Theme::font_size_ratio(0.82)))
                            .when(open, |name| name.font_weight(gpui::FontWeight::SEMIBOLD))
                            .child(crate::localization::text(step.key())),
                    )
                    // A zero-height, transparent semibold copy of the name:
                    // the step is always as wide as its bold (open) label, so
                    // opening it never nudges the steps after it.
                    .child(
                        div()
                            .h_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(Theme::font_size_ratio(0.82)))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(gpui::transparent_black())
                            .child(crate::localization::text(step.key())),
                    )
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(Theme::font_size_ratio(0.75)))
                            .text_color(color)
                            .child(crate::localization::text(state.key())),
                    )
                    // Zero-height, transparent copies of every state label:
                    // they size the step, so a state change never moves the
                    // steps after it.
                    .children(StepState::ALL.into_iter().map(|reserved| {
                        div()
                            .h_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(Theme::font_size_ratio(0.75)))
                            .text_color(gpui::transparent_black())
                            .child(crate::localization::text(reserved.key()))
                    })),
            )
            .into_any_element()
    }

    /// The nine pipeline stages with their status in words, on the
    /// destination step where the dry run and the write report.
    fn render_pipeline_stages(&self) -> AnyElement {
        let statuses = stage_statuses(StageInputs {
            relational: self.draft.source == SourceKind::Relational,
            source_previewed: self.snapshot.is_some(),
            chunks_previewed: !self.previews.is_empty(),
            plan: self.plan.as_ref(),
            run: self.run.as_ref(),
            running: self.ops.pipeline.is_active() || self.ops.preview.is_active(),
            index_configured: self.draft.index != IndexChoice::None,
            evaluation_configured: self.draft.suite_path().is_some(),
            failed_at: self.failed_at,
        });
        // Nine even columns on one row: a wrapping row left the ninth stage
        // (Evaluate) alone on a second line. A narrow pane wraps the words
        // inside each column instead.
        let columns = u16::try_from(statuses.len()).unwrap_or(u16::MAX).max(1);
        let mut graph = div()
            .grid()
            .grid_cols(columns)
            .items_center()
            .gap(px(Theme::scaled(10.0)));
        for (stage, status) in statuses {
            let color = match status {
                StageStatus::Done => Theme::success(),
                StageStatus::Failed => Theme::error(),
                StageStatus::Running | StageStatus::Planned | StageStatus::Previewed => {
                    Theme::info()
                }
                _ => Theme::text_dim(),
            };
            // A quiet step: a status dot, the stage name and its status in
            // words. No box or border, so the stages never read as buttons.
            let dot_size = px(Theme::scaled(7.0));
            let dot = div().size(dot_size).flex_shrink_0().rounded_full();
            let dot = match status {
                StageStatus::Done | StageStatus::Failed => dot.bg(color),
                StageStatus::Running | StageStatus::Planned | StageStatus::Previewed => {
                    dot.border_1().border_color(color).bg(color.opacity(0.35))
                }
                _ => dot.border_1().border_color(Theme::text_dim()),
            };
            graph = graph.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .min_w_0()
                    .gap(px(Theme::scaled(5.0)))
                    .child(dot)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.82)))
                                    .child(crate::localization::text(stage_key(stage))),
                            )
                            .child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.75)))
                                    .text_color(color)
                                    .child(crate::localization::text(stage_status_key(status))),
                            )
                            // Zero-height, transparent copies of every label
                            // this stage can show: they size its width, so a
                            // status change never reflows the stages after it.
                            .children(reserved_stage_statuses(status).into_iter().map(
                                |reserved| {
                                    div()
                                        .h_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_size(px(Theme::font_size_ratio(0.75)))
                                        .text_color(gpui::transparent_black())
                                        .child(crate::localization::text(stage_status_key(
                                            reserved,
                                        )))
                                },
                            )),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(section_label("lance.ingestion.pipeline_stages_label"))
            .child(graph)
            .into_any_element()
    }

    /// Back / Next on the left; Dry run and Run and write on the right, so
    /// both stay reachable from every step.
    pub(super) fn render_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let production = self.draft.isolation == TargetIsolation::Production;
        let write_blocked = busy
            || !self.profile_writable
            || self.plan.is_none()
            || !self.draft.approvals.target_write
            || (production && !self.draft.approvals.production_write);
        let write_reason = write_blocker(
            busy,
            self.profile_writable,
            self.plan.is_some(),
            self.draft.approvals.target_write,
            production && !self.draft.approvals.production_write,
        )
        .map(crate::localization::text);
        let previous = self.step.previous();
        let next = self.step.next();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_t_1()
            .border_color(Theme::border())
            .child(
                disabled_edge(
                    Button::new("ingest-step-back").outline(),
                    previous.is_none(),
                )
                .label(crate::localization::text("lance.ingestion.back_button"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(step) = previous {
                        this.open_step(step, cx);
                    }
                })),
            )
            .child(
                disabled_edge(Button::new("ingest-step-next").outline(), next.is_none())
                    .label(crate::localization::text("lance.ingestion.next_button"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(step) = next {
                            this.open_step(step, cx);
                        }
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .children(write_reason.clone().map(note)),
            )
            .child(
                step_button("ingest-plan", "lance.ingestion.plan_button", busy)
                    .when(self.snapshot.is_some(), |button| button.primary())
                    .on_click(cx.listener(|this, _, _, cx| this.plan(cx))),
            )
            // Outlined while blocked: a disabled red fill fades to near
            // invisible against the canvas.
            .child(disabled_because(
                danger_style(
                    step_button(
                        "ingest-write",
                        "lance.ingestion.write_button",
                        write_blocked,
                    ),
                    !write_blocked,
                )
                .on_click(cx.listener(|this, _, _, cx| this.run_write(false, cx))),
                write_reason,
            ))
            .into_any_element()
    }

    /// One progress or result line at the end of the stage graph row,
    /// which already has height, so starting or finishing an operation
    /// never moves the form below it. Progress outranks the last result.
    fn render_status(&self) -> AnyElement {
        self.announce_outcomes();
        div()
            .flex_1()
            .min_w(px(Theme::scaled(160.0)))
            .flex()
            .flex_row()
            .justify_end()
            .overflow_hidden()
            .children(self.status_lines().into_iter().next())
            .into_any_element()
    }

    /// Announces a finished step's receipt or failure once, in the words the
    /// step row and error line show. Nothing is final while a step runs.
    fn announce_outcomes(&self) {
        let busy = self.busy();
        let receipt = self
            .status
            .as_ref()
            .map(|(key, value)| status_line_text(key, value));
        let failure = self
            .error
            .as_ref()
            .map(|error| error_line_text(error.key, &error.detail));
        for (slot, outcome) in [("receipt", receipt), ("failure", failure)] {
            let outcome = outcome.filter(|_| !busy);
            self.announcer.observe(slot, outcome.as_deref());
        }
    }

    /// Errors, then the draft error (a field's error also shows beside the
    /// field), in priority order. Each line has the verdict sentence's text
    /// size and padding, so swapping the verdict for a problem (or back)
    /// keeps the line's height and the form below never moves.
    fn problem_lines(&self) -> Vec<AnyElement> {
        let mut lines = Vec::new();
        if let Some(error) = &self.error {
            lines.push(problem_line(
                error_line_text(error.key, &error.detail),
                Theme::error(),
            ));
        }
        if let Some(error) = self.draft_error.as_ref() {
            // A field's error also shows beside that field; repeating it here
            // keeps a Dry run blocked by a field far up the form from looking
            // like it did nothing.
            lines.push(problem_line(draft_error_text(error), Theme::warning()));
        }
        lines
    }

    /// The lab's verdict sentence (see [`ingest_verdict`]).
    fn render_verdict(&self) -> AnyElement {
        let preview = self.snapshot.as_ref().map(|snapshot| {
            (
                snapshot.records.len(),
                snapshot.rejected_count,
                snapshot
                    .columns
                    .iter()
                    .filter(|column| column.mapped)
                    .count(),
            )
        });
        let unfinished = unfinished_plan_step(&self.step_facts());
        let verdict = ingest_verdict(
            preview,
            self.plan.as_ref().map(RunFacts::from),
            self.run.as_ref().map(RunFacts::from),
        );
        match verdict {
            IngestVerdict::NotPreviewed => verdict_line(
                crate::localization::text("lance.ingestion.verdict_not_previewed"),
                VerdictTone::Neutral,
            ),
            IngestVerdict::Previewed {
                records,
                rejected: 0,
                mapped,
            } if unfinished.is_some() => {
                // Not "ready to plan" while a step the plan needs is blank or
                // holds a value it cannot use: the verdict follows the chips.
                let key = match unfinished {
                    Some(LabStep::Source) => "lance.ingestion.verdict_previewed_finish_source",
                    Some(LabStep::Chunking) => "lance.ingestion.verdict_previewed_finish_chunking",
                    Some(LabStep::Embedding) => {
                        "lance.ingestion.verdict_previewed_finish_embedding"
                    }
                    _ => "lance.ingestion.verdict_previewed_finish_destination",
                };
                verdict_line(
                    crate::localization::format(key, &[("records", records), ("mapped", mapped)]),
                    VerdictTone::Warning,
                )
            }
            IngestVerdict::Previewed {
                records,
                rejected: 0,
                mapped,
            } => verdict_line(
                crate::localization::format(
                    "lance.ingestion.verdict_previewed",
                    &[("records", records), ("mapped", mapped)],
                ),
                VerdictTone::Neutral,
            ),
            IngestVerdict::Previewed {
                records,
                rejected,
                mapped,
            } => verdict_line(
                crate::localization::format(
                    "lance.ingestion.verdict_previewed_rejected",
                    &[
                        ("records", crate::localization::count(records)),
                        ("rejected", crate::localization::count(rejected)),
                        ("mapped", crate::localization::count(mapped)),
                    ],
                ),
                VerdictTone::Warning,
            ),
            IngestVerdict::Planned(facts) => verdict_line(
                crate::localization::format(
                    "lance.ingestion.verdict_planned",
                    &[
                        ("table", facts.table),
                        ("new", crate::localization::count(facts.new_records)),
                        ("changed", crate::localization::count(facts.changed_records)),
                        ("unchanged", crate::localization::count(facts.unchanged)),
                    ],
                ),
                VerdictTone::Neutral,
            ),
            IngestVerdict::Written(facts) => match facts.version {
                Some(version) => verdict_line(
                    crate::localization::format(
                        "lance.ingestion.verdict_written_version",
                        &[
                            ("chunks", crate::localization::count(facts.chunks_written)),
                            ("table", facts.table),
                            ("version", version.to_string()),
                        ],
                    ),
                    VerdictTone::Good,
                ),
                None => verdict_line(
                    crate::localization::format(
                        "lance.ingestion.verdict_written",
                        &[
                            ("chunks", crate::localization::count(facts.chunks_written)),
                            ("table", facts.table),
                        ],
                    ),
                    VerdictTone::Good,
                ),
            },
            IngestVerdict::NoChange(facts) => verdict_line(
                crate::localization::format(
                    "lance.ingestion.verdict_no_change",
                    &[("table", facts.table)],
                ),
                VerdictTone::Good,
            ),
            IngestVerdict::Failed(facts) => verdict_line(
                crate::localization::format(
                    "lance.ingestion.verdict_failed",
                    &[("table", facts.table)],
                ),
                VerdictTone::Error,
            ),
        }
    }

    fn status_lines(&self) -> Vec<AnyElement> {
        let mut lines = Vec::new();
        for (key, active) in [
            ("lance.ingestion.previewing", self.ops.preview.is_active()),
            ("lance.ingestion.chunking", self.ops.chunks.is_active()),
            ("lance.ingestion.running", self.ops.pipeline.is_active()),
            (
                "lance.ingestion.metadata_running",
                self.ops.metadata.is_active(),
            ),
            ("lance.ingestion.joining", self.ops.join.is_active()),
        ] {
            if active {
                lines.push(status_line(key, Theme::info()));
            }
        }
        if let Some((key, value)) = &self.status {
            lines.push(
                // A quiet receipt in the step row; the verdict below says
                // what it means.
                // It ends with an ellipsis when the steps leave too little
                // room, never clipping its start.
                div()
                    .min_w_0()
                    .truncate()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(status_line_text(key, value))
                    .into_any_element(),
            );
        }
        lines
    }

    pub(super) fn render_source(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let mut pane = page().child(row().child(self.select_field(
            "lance.ingestion.source_kind_label",
            &self.selects.source,
            busy,
        )));
        match self.draft.source {
            SourceKind::Relational => {
                pane = pane
                    .child(row().child(self.select_field(
                        "lance.ingestion.connection_label",
                        &self.selects.connection,
                        busy,
                    )))
                    .child(field(
                        field_key(DraftField::Query),
                        Textarea::new(&self.query_input).into_any_element(),
                    ))
                    .child(error_slot(self.field_error(DraftField::Query)))
                    .child(note_text("lance.ingestion.read_only_note"));
                if self.relational_profiles.is_empty() {
                    pane = pane.child(warning_text(crate::localization::text(
                        "lance.ingestion.no_connections",
                    )));
                }
            }
            SourceKind::File => {
                pane = pane.child(
                    row()
                        .child(self.input_field(DraftField::FilePath))
                        .child(slotted(
                            field_button(
                                "ingest-browse-file",
                                "lance.ingestion.browse_file_button",
                                busy,
                            )
                            .on_click(
                                cx.listener(|this, _, _, cx| this.browse(DraftField::FilePath, cx)),
                            ),
                        ))
                        .child(self.select_field(
                            "lance.ingestion.format_label",
                            &self.selects.format,
                            busy,
                        )),
                );
            }
            SourceKind::Parquet => {
                pane = pane
                    .child(
                        row()
                            .child(self.input_field(DraftField::ParquetUri))
                            .child(slotted(
                                field_button(
                                    "ingest-browse-parquet",
                                    "lance.ingestion.browse_parquet_button",
                                    busy,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| this.browse(DraftField::ParquetUri, cx),
                                )),
                            ))
                            .child(self.input_field(DraftField::ParquetBatchSize)),
                    )
                    .child(
                        row().child(
                            approve_network_checkbox("ingest-parquet-approve-network")
                                .checked(self.draft.approvals.network)
                                .disabled(busy)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.draft.approvals.network = *checked;
                                    this.metadata_index = None;
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(note_text("lance.ingestion.parquet_s3_note"));
            }
            SourceKind::Documents => {
                pane = pane
                    .child(
                        row()
                            .child(self.input_field(DraftField::DocsRoot))
                            .child(slotted(
                                field_button(
                                    "ingest-browse-docs",
                                    "lance.ingestion.browse_docs_button",
                                    busy,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| this.browse(DraftField::DocsRoot, cx),
                                )),
                            )),
                    )
                    .child(note_text("lance.ingestion.documents_note"));
            }
            SourceKind::Pdf => {
                pane = pane.child(warning_text(crate::localization::text(
                    "lance.ingestion.pdf_unavailable",
                )));
            }
        }
        if matches!(
            self.draft.source,
            SourceKind::Relational | SourceKind::File | SourceKind::Parquet
        ) {
            pane = pane
                .child(
                    row()
                        .child(self.column_field(DraftField::IdColumn, cx))
                        .child(self.column_field(DraftField::TextColumns, cx))
                        .child(self.column_field(DraftField::MetadataColumns, cx)),
                )
                .child(
                    row()
                        .child(self.column_field(DraftField::TimestampColumn, cx))
                        .child(self.column_field(DraftField::RedactColumns, cx))
                        .child(self.input_field(DraftField::MaxRecords)),
                )
                .child(note_text("lance.ingestion.columns_hint"));
        }
        pane = pane.child(
            row().child(
                step_button(
                    "ingest-preview",
                    "lance.ingestion.preview_button",
                    busy || self.draft.source == SourceKind::Pdf,
                )
                // One filled step at a time: Preview until a snapshot
                // exists, then Plan.
                .when(self.snapshot.is_none(), |button| button.primary())
                .on_click(cx.listener(|this, _, _, cx| this.preview_source(cx))),
            ),
        );
        let Some(snapshot) = &self.snapshot else {
            return pane
                .child(note_text("lance.ingestion.no_preview"))
                .into_any_element();
        };
        pane = pane.child(note(crate::localization::format(
            "lance.ingestion.snapshot_summary",
            &[
                (
                    "records",
                    crate::localization::count(snapshot.records.len()),
                ),
                (
                    "rejected",
                    crate::localization::count(snapshot.rejected_count),
                ),
                (
                    "source",
                    source_display_name(&snapshot.identity, &self.relational_profiles),
                ),
                ("time", snapshot_time_text(&snapshot.snapshot_time)),
            ],
        )));
        if snapshot.truncated {
            pane = pane.child(warning_text(crate::localization::text(
                "lance.ingestion.snapshot_truncated",
            )));
        }
        let secrets: Vec<String> = snapshot
            .columns
            .iter()
            .filter(|column| column.secret_like)
            .map(|column| column.name.clone())
            .collect();
        if !secrets.is_empty() {
            pane = pane.child(warning_text(crate::localization::text(
                "lance.ingestion.secret_columns_note",
            )));
            let mut approvals = row();
            for (index, column) in secrets.into_iter().enumerate() {
                let checked = self.draft.approved_secret_columns.contains(&column);
                let name = column.clone();
                approvals = approvals.child(
                    Checkbox::new(("ingest-secret", index))
                        .label(crate::localization::format(
                            "lance.ingestion.approve_secret_label",
                            &[("column", &column)],
                        ))
                        .checked(checked)
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            this.toggle_secret_approval(name.clone(), *checked, cx);
                        })),
                );
            }
            pane = pane.child(approvals);
        }
        pane.child(resizable_pane(
            "lance.ingestion.columns_label",
            self.grids.columns.as_ref(),
            "lance.ingestion.no_columns",
            150.0,
            cx,
        ))
        .child(resizable_pane(
            "lance.ingestion.records_label",
            self.grids.records.as_ref(),
            "lance.ingestion.no_records",
            180.0,
            cx,
        ))
        .into_any_element()
    }

    pub(super) fn render_chunking(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        // Top-aligned: a field's error line under it must not lift its label
        // above its neighbours'.
        let mut settings = row()
            .items_start()
            .child(self.select_field(
                "lance.ingestion.strategy_label",
                &self.selects.strategy,
                busy,
            ))
            .child(self.input_field(DraftField::ChunkSize))
            .child(self.input_field(DraftField::ChunkOverlap))
            .child(self.select_field(
                "lance.ingestion.tokenizer_label",
                &self.selects.tokenizer,
                busy,
            ));
        if self.draft.chars_per_token {
            settings = settings.child(self.input_field(DraftField::CharsPerToken));
        }
        let mut pane = page()
            .child(settings)
            .child(note_text("lance.ingestion.chunk_size_note"))
            .child(field(
                "lance.ingestion.sample_label",
                Textarea::new(&self.sample_input).into_any_element(),
            ))
            .child(
                row().child(
                    step_button("ingest-compare", "lance.ingestion.compare_button", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.compare_chunks(cx))),
                ),
            );
        if self.previews.is_empty() {
            return pane.into_any_element();
        }
        pane = pane
            .child(note_text("lance.ingestion.token_estimate_note"))
            .child(resizable_pane(
                "lance.ingestion.comparison_label",
                self.grids.comparison.as_ref(),
                "lance.ingestion.no_comparison",
                140.0,
                cx,
            ));
        if let Some((kind, preview)) = self.previews.get(self.preview_index) {
            pane = pane.child(note(crate::localization::format(
                "lance.ingestion.boundaries_for",
                &[("strategy", crate::localization::text(kind.key()))],
            )));
            if !preview.truncation_warnings.is_empty() {
                pane = pane.child(warning_text(crate::localization::format(
                    "lance.ingestion.truncation_warning",
                    &[(
                        "count",
                        crate::localization::count(preview.truncation_warnings.len()),
                    )],
                )));
            }
        }
        pane.child(resizable_pane(
            "lance.ingestion.chunks_label",
            self.grids.chunks.as_ref(),
            "lance.ingestion.no_chunks",
            200.0,
            cx,
        ))
        .into_any_element()
    }

    pub(super) fn render_embedding(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let mut pane = page()
            .child(
                row()
                    .items_start()
                    .child(self.select_field(
                        "lance.search.embedding_profile_select_label",
                        &self.selects.embedding_profile,
                        busy,
                    ))
                    .child(self.select_field(
                        "lance.ingestion.provider_label",
                        &self.selects.provider,
                        busy,
                    ))
                    .child(self.input_field(DraftField::Model))
                    .child(self.input_field(DraftField::Dimensions))
                    .child(self.input_field(DraftField::BatchSize))
                    .child(self.input_field(DraftField::MaxInputTokens)),
            )
            .child(
                row()
                    .items_start()
                    .child(self.input_field(DraftField::PricePerMillion))
                    .child(self.input_field(DraftField::BudgetCost))
                    .child(self.input_field(DraftField::BudgetTokens)),
            )
            .child(note_text(match self.draft.provider {
                ProviderKind::Fixture => "lance.ingestion.fixture_note",
                ProviderKind::Ollama | ProviderKind::Mlx | ProviderKind::OpenAi => {
                    "lance.ingestion.local_provider_note"
                }
            }))
            .child(
                row()
                    .child(
                        Checkbox::new("ingest-approve-paid")
                            .label(crate::localization::text(
                                "lance.ingestion.approve_paid_label",
                            ))
                            .checked(self.draft.approvals.paid_calls)
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.draft.approvals.paid_calls = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        approve_network_checkbox("ingest-approve-network")
                            .checked(self.draft.approvals.network)
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.draft.approvals.network = *checked;
                                this.metadata_index = None;
                                cx.notify();
                            })),
                    ),
            );
        let estimate = self
            .plan
            .as_ref()
            .and_then(|plan| plan.cost_estimate.clone());
        match (estimate, self.draft.embedding()) {
            (Some(estimate), Ok(embedding)) => {
                pane = pane
                    .child(note(crate::localization::format(
                        "lance.ingestion.cost_estimate",
                        &[
                            (
                                "tokens",
                                crate::localization::count(estimate.token_estimate),
                            ),
                            ("cost", format!("{:.4}", estimate.estimated_cost)),
                            ("currency", estimate.currency.clone()),
                        ],
                    )))
                    .child(note_text("lance.ingestion.cost_basis_note"))
                    .child(note(budget_text(&budget_state(
                        &embedding,
                        &estimate,
                        self.draft.approvals.paid_calls,
                    ))));
            }
            _ => pane = pane.child(note_text("lance.ingestion.cost_needs_plan")),
        }
        pane.into_any_element()
    }

    pub(super) fn render_target(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let production = self.draft.isolation == TargetIsolation::Production;
        let mut pane = page()
            .child(
                row()
                    .child(self.input_field(DraftField::Name))
                    .child(self.input_field(DraftField::TargetPath))
                    .child(slotted(
                        field_button(
                            "ingest-browse-target",
                            "lance.ingestion.browse_target_button",
                            busy,
                        )
                        .on_click(
                            cx.listener(|this, _, _, cx| this.browse(DraftField::TargetPath, cx)),
                        ),
                    ))
                    .child(self.input_field(DraftField::TargetTable)),
            )
            .child(
                row()
                    .child(self.select_field(
                        "lance.ingestion.isolation_label",
                        &self.selects.isolation,
                        busy,
                    ))
                    .child(self.select_field(
                        "lance.ingestion.delete_policy_label",
                        &self.selects.delete_policy,
                        busy,
                    )),
            )
            .child(
                row()
                    .child(self.input_field(DraftField::CheckpointPath))
                    .child(self.input_field(DraftField::BatchFlushRows))
                    .child(slotted(
                        Checkbox::new("ingest-resume-checkpoint")
                            .label(crate::localization::text(
                                "lance.ingestion.resume_checkpoint_label",
                            ))
                            .checked(self.draft.resume_checkpoint)
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.draft.resume_checkpoint = *checked;
                                cx.notify();
                            })),
                    ))
                    .child(slotted(
                        Checkbox::new("ingest-incremental")
                            .label(crate::localization::text(
                                "lance.ingestion.incremental_label",
                            ))
                            .checked(self.draft.incremental)
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.draft.incremental = *checked;
                                cx.notify();
                            })),
                    )),
            );
        pane = pane.child(self.render_stages(busy, cx));
        if let Ok(config) = self.draft.to_config() {
            pane = pane.child(note(crate::localization::format(
                "lance.ingestion.writes_table",
                &[("table", config.target.resolved_table())],
            )));
        }
        if production {
            pane = pane.child(warning_text(crate::localization::text(
                "lance.ingestion.production_warning",
            )));
        }
        pane = pane.child(note_text("lance.ingestion.acl_note"));
        let mut approvals = row().child(
            Checkbox::new("ingest-allow-write")
                .label(crate::localization::text(
                    "lance.ingestion.allow_write_label",
                ))
                .checked(self.draft.approvals.target_write)
                .disabled(busy)
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.draft.approvals.target_write = *checked;
                    cx.notify();
                })),
        );
        if production {
            approvals = approvals.child(
                Checkbox::new("ingest-allow-production")
                    .label(crate::localization::text(
                        "lance.ingestion.allow_production_label",
                    ))
                    .checked(self.draft.approvals.production_write)
                    .disabled(busy)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.draft.approvals.production_write = *checked;
                        cx.notify();
                    })),
            );
        }
        // Dry run and Run and write live in the footer, reachable from
        // every step; this step reports what they did.
        pane = pane.child(approvals).child(self.render_pipeline_stages());
        let shown = self.run.as_ref().or(self.plan.as_ref());
        if let Some(run) = shown {
            let status = crate::localization::text(super::text::run_status_key(run.status));
            let table = run.target.table.clone();
            // A dry run writes nothing, so it has no destination version to name.
            let summary = match run.destination_version {
                Some(version) => crate::localization::format(
                    "lance.ingestion.run_summary",
                    &[
                        ("status", status),
                        ("table", table),
                        ("version", version.to_string()),
                    ],
                ),
                None => crate::localization::format(
                    "lance.ingestion.run_summary_no_version",
                    &[("status", status), ("table", table)],
                ),
            };
            pane = pane.child(note(summary));
            if !run.truncation_warnings.is_empty() {
                pane = pane.child(warning_text(crate::localization::format(
                    "lance.ingestion.run_truncation_warning",
                    &[(
                        "count",
                        crate::localization::count(run.truncation_warnings.len()),
                    )],
                )));
            }
            for warning in &run.warnings {
                pane = pane.child(warning_text(super::text::run_warning_text(warning)));
            }
            if let Some(error) = &run.error {
                pane = pane.child(error_text(crate::localization::format(
                    "lance.ingestion.run_error",
                    &[("detail", error.clone())],
                )));
            }
            pane = pane.child(resizable_pane(
                "lance.ingestion.counts_label",
                self.grids.counts.as_ref(),
                "lance.ingestion.no_counts",
                200.0,
                cx,
            ));
        }
        pane.into_any_element()
    }

    pub(super) fn render_history(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let hash = self
            .draft
            .to_config()
            .ok()
            .map(|config| config.config_hash());
        let resume = self
            .selected_history_run(cx)
            .map(|run| resume_state(run, hash.as_deref()));
        let production = self.draft.isolation == TargetIsolation::Production;
        let can_resume = self.profile_writable
            && resume == Some(ResumeState::Resumable)
            && self.plan.is_some()
            && self.draft.approvals.target_write
            && !(production && !self.draft.approvals.production_write);
        let mut pane = page().child(
            row()
                .child(
                    step_button("ingest-history", "lance.ingestion.history_button", busy)
                        .on_click(cx.listener(|this, _, _, cx| this.load_history(cx))),
                )
                .child(
                    step_button(
                        "ingest-resume",
                        "lance.ingestion.resume_button",
                        busy || !can_resume,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.run_write(true, cx))),
                ),
        );
        pane = match resume {
            Some(ResumeState::ConfigChanged) => {
                pane.child(note_text("lance.ingestion.resume_config_changed"))
            }
            Some(ResumeState::NotResumable) => {
                pane.child(note_text("lance.ingestion.resume_not_needed"))
            }
            Some(ResumeState::Resumable) if !can_resume => {
                pane.child(note_text("lance.ingestion.resume_needs_plan"))
            }
            _ => pane,
        };
        if self.history.is_empty() {
            return pane
                .child(empty_text("lance.ingestion.history_empty"))
                .into_any_element();
        }
        pane.child(resizable_pane(
            "lance.ingestion.history_grid_label",
            self.grids.history.as_ref(),
            "lance.ingestion.no_history",
            170.0,
            cx,
        ))
        .into_any_element()
    }

    pub(super) fn render_export(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let mut pane = page().child(
            row().child(
                step_button("ingest-export", "lance.ingestion.export_button", busy)
                    .on_click(cx.listener(|this, _, _, cx| this.build_export(cx))),
            ),
        );
        let Some(export) = &self.export else {
            return pane.into_any_element();
        };
        pane = pane.child(note(crate::localization::format(
            "lance.ingestion.export_ready",
            &[("file", &export.config_file_name)],
        )));
        for note_line in &export.notes {
            pane = pane.child(note(note_line.clone()));
        }
        let mut buttons = row();
        for (index, (part, copy_key, save_key)) in [
            (
                ExportPart::Config,
                "lance.ingestion.copy_config_button",
                "lance.ingestion.save_config_button",
            ),
            (
                ExportPart::Shell,
                "lance.ingestion.copy_shell_button",
                "lance.ingestion.save_shell_button",
            ),
            (
                ExportPart::Python,
                "lance.ingestion.copy_python_button",
                "lance.ingestion.save_python_button",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            buttons = buttons
                .child(
                    Button::new(("ingest-copy-export", index))
                        .label(crate::localization::text(copy_key))
                        .on_click(cx.listener(move |this, _, _, cx| this.copy_export(part, cx))),
                )
                .child(
                    Button::new(("ingest-save-export", index))
                        .disabled_edged(busy)
                        .label(crate::localization::text(save_key))
                        .on_click(cx.listener(move |this, _, _, cx| this.save_export(part, cx))),
                );
        }
        pane.child(buttons).into_any_element()
    }
}

#[cfg(test)]
mod write_blocker_tests {
    use super::write_blocker;

    #[test]
    fn the_write_reason_names_the_next_missing_step() {
        assert_eq!(
            write_blocker(false, false, true, true, false),
            Some("lance.management.gate_profile_read_only")
        );
        assert_eq!(
            write_blocker(false, true, false, false, true),
            Some("lance.ingestion.plan_first_note")
        );
        assert_eq!(
            write_blocker(false, true, true, false, true),
            Some("lance.ingestion.write_needs_approval")
        );
        assert_eq!(
            write_blocker(false, true, true, true, true),
            Some("lance.ingestion.write_needs_production_approval")
        );
        assert_eq!(write_blocker(false, true, true, true, false), None);
        assert_eq!(write_blocker(true, false, false, false, true), None);
    }
}
