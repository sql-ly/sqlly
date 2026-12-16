//! Toolbar, bindings form, open report, scan findings and export review.

use super::model::{ProjectVerdict, missing_kind_key, missing_row, project_verdict, scan_kind_key};
use super::text::{
    error_line_text, missing_detail_text, project_problem_text, scan_limit_text, status_line_text,
};
use super::*;
use crate::lance::view_support::{DisabledWhy as _, reason};
use crate::lance::view_support::{VerdictTone, verdict_line};

impl ProjectsView {
    pub(super) fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let mut bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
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
                    .child(crate::localization::text("lance.projects.title")),
            )
            .child(
                Button::new("projects-open-folder")
                    // Filled only until a project is open.
                    .when(self.project.is_none(), |button| button.primary())
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(crate::localization::text("lance.projects.open_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.choose_project(cx))),
            )
            .child(
                Button::new("projects-new")
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(crate::localization::text("lance.projects.new_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.new_project(cx))),
            )
            .child(
                Button::new("projects-refresh")
                    .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(|| {
                        reason(
                            self.project.is_none(),
                            "lance.disabled_reason.projects_needs_project",
                        )
                    }))
                    .label(crate::localization::text("lance.projects.refresh_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );
        if busy {
            let requested = [
                &self.load_operation,
                &self.open_operation,
                &self.save_operation,
            ]
            .iter()
            .any(|operation| operation.phase() == OperationPhase::CancelRequested);
            bar = bar.child(
                Button::new("projects-cancel")
                    .disabled_why(reason(requested, "lance.disabled_reason.cancelling"))
                    .label(crate::localization::text("lance.projects.cancel_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_active_operation(cx);
                    })),
            );
        }
        bar.into_any_element()
    }

    pub(super) fn render_status(&self) -> Vec<AnyElement> {
        let mut lines = Vec::new();
        for (key, active) in [
            ("lance.projects.loading", self.load_operation.is_active()),
            ("lance.projects.checking", self.open_operation.is_active()),
            ("lance.projects.writing", self.save_operation.is_active()),
        ] {
            if active {
                lines.push(status_line(key, Theme::info()));
            }
        }
        if let Some((key, value)) = &self.status {
            lines.push(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .text_color(Theme::success())
                    .child(status_line_text(key, value))
                    .into_any_element(),
            );
        }
        if let Some(error) = &self.error {
            lines.push(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .child(error_text(if let Some(problem) = &error.problem {
                        error_line_text(error.key, &project_problem_text(problem))
                    } else if let Some(limit) = error.scan_limit {
                        error_line_text(error.key, &scan_limit_text(limit))
                    } else {
                        error_line_text(error.key, &error.detail)
                    }))
                    .into_any_element(),
            );
        }
        lines
    }

    /// The answer first: whether the open project can run here.
    pub(super) fn render_verdict(&self) -> AnyElement {
        let verdict = project_verdict(
            self.project
                .as_ref()
                .map(|project| project.manifest.datasets.len()),
            self.report
                .as_ref()
                .map(|report| (report.bound.len(), report.missing.len())),
        );
        match verdict {
            ProjectVerdict::NoProject => verdict_line(
                crate::localization::text("lance.projects.empty"),
                VerdictTone::Neutral,
            ),
            ProjectVerdict::NotChecked { datasets } => verdict_line(
                if datasets == 1 {
                    crate::localization::text("lance.projects.verdict_not_checked_one")
                } else {
                    crate::localization::format(
                        "lance.projects.verdict_not_checked",
                        &[("datasets", datasets)],
                    )
                },
                VerdictTone::Neutral,
            ),
            ProjectVerdict::Ready { bound } => verdict_line(
                if bound == 1 {
                    crate::localization::text("lance.projects.ready_one")
                } else {
                    crate::localization::format("lance.projects.ready", &[("count", bound)])
                },
                VerdictTone::Good,
            ),
            ProjectVerdict::NotReady { missing } => verdict_line(
                crate::localization::format("lance.projects.not_ready", &[("count", missing)]),
                VerdictTone::Warning,
            ),
        }
    }

    pub(super) fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(project) = &self.project else {
            return note_text("lance.projects.empty_references_note");
        };
        let manifest = &project.manifest;
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .child(note(crate::localization::format(
                "lance.projects.summary",
                &[
                    ("name", &manifest.name),
                    (
                        "datasets",
                        &crate::localization::count(manifest.datasets.len()),
                    ),
                    (
                        "searches",
                        &crate::localization::count(manifest.saved_searches.len()),
                    ),
                    (
                        "experiments",
                        &crate::localization::count(manifest.experiments.len()),
                    ),
                    ("suites", &crate::localization::count(manifest.suites.len())),
                    ("notes", &crate::localization::count(manifest.notes.len())),
                ],
            )))
            .child(note(crate::localization::format(
                "lance.projects.folder",
                &[("path", &project.dir.display().to_string())],
            )))
            .child(note_text(if manifest.sample_bundle.is_some() {
                "lance.projects.has_bundle"
            } else {
                "lance.projects.references_note"
            }));
        body = body.child(if project.scan.passed() {
            note(if project.scan.files_scanned == 1 {
                crate::localization::text("lance.projects.scan_passed_one")
            } else {
                crate::localization::format(
                    "lance.projects.scan_passed",
                    &[(
                        "count",
                        &crate::localization::count(project.scan.files_scanned),
                    )],
                )
            })
        } else {
            warning_text(if project.scan.findings.len() == 1 {
                crate::localization::text("lance.projects.scan_findings_one")
            } else {
                crate::localization::format(
                    "lance.projects.scan_findings",
                    &[(
                        "count",
                        &crate::localization::count(project.scan.findings.len()),
                    )],
                )
            })
        });
        if !project.scan.passed() {
            body = body.child(resizable_pane(
                "lance.projects.scan_label",
                self.scan_grid.as_ref(),
                "lance.projects.no_findings",
                150.0,
                cx,
            ));
        }
        body = body
            .child(self.render_bindings(cx))
            .child(self.render_report(cx))
            .child(self.render_export(cx));
        body.into_any_element()
    }

    fn render_bindings(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let mut form = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(12.0)))
            .child(field(
                "lance.projects.environment_label",
                Select::new(&self.environment_select)
                    .disabled(busy)
                    .into_any_element(),
            ));
        for (name, select) in &self.connection_selects {
            form = form.child(parameter_field(
                name,
                true,
                Select::new(select).disabled(busy).into_any_element(),
            ));
        }
        for (name, input) in &self.text_inputs {
            form = form.child(parameter_field(
                name,
                false,
                Input::new(input).disabled(busy).into_any_element(),
            ));
        }
        let mut pane = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(section_label("lance.projects.bindings_label"))
            .child(note_text("lance.projects.bindings_note"))
            .child(form);
        if !self.connection_selects.is_empty() && self.lance_profiles.is_empty() {
            pane = pane.child(warning_text(crate::localization::text(
                "lance.projects.no_lance_connections",
            )));
        }
        pane.child(
            div().flex().flex_row().child(
                Button::new("projects-bind")
                    .primary()
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(crate::localization::text("lance.projects.bind_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.open_with_bindings(cx))),
            ),
        )
        .into_any_element()
    }

    fn render_report(&self, cx: &App) -> AnyElement {
        let Some(report) = &self.report else {
            return note_text("lance.projects.not_checked");
        };
        // Ready / not ready is the panel's verdict at the top.
        let mut pane = div().flex().flex_col().gap(px(Theme::scaled(8.0)));
        pane = pane
            .child(note_text("lance.projects.head_note"))
            .child(resizable_pane(
                "lance.projects.bound_label",
                self.bound_grid.as_ref(),
                "lance.projects.none_bound",
                140.0,
                cx,
            ));
        if !report.missing.is_empty() {
            pane = pane.child(resizable_pane(
                "lance.projects.missing_label",
                self.missing_grid.as_ref(),
                "lance.projects.none_missing",
                160.0,
                cx,
            ));
        }
        pane.into_any_element()
    }

    fn render_export(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy();
        let mut pane = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(section_label("lance.projects.export_label"))
            .child(note_text("lance.projects.export_note"));
        let mut buttons = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(Theme::scaled(8.0)))
            .child(
                Button::new("projects-save")
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(crate::localization::text("lance.projects.save_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.save_canonical(cx))),
            )
            .child(
                Button::new("projects-scan-export")
                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                    .label(crate::localization::text(
                        "lance.projects.scan_export_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.review_export(cx))),
            );
        if let Some(review) = &self.export_review {
            let ready = review.report.passed() || review.acknowledged;
            buttons =
                buttons.child(
                    Button::new("projects-export")
                        .primary()
                        .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(|| {
                            reason(!ready, "lance.disabled_reason.projects_needs_review")
                        }))
                        .label(crate::localization::text("lance.projects.export_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.choose_export_folder(cx))),
                );
            pane = pane.child(if review.report.passed() {
                note(if review.report.files_scanned == 1 {
                    crate::localization::text("lance.projects.export_scan_passed_one")
                } else {
                    crate::localization::format(
                        "lance.projects.export_scan_passed",
                        &[(
                            "count",
                            &crate::localization::count(review.report.files_scanned),
                        )],
                    )
                })
            } else {
                warning_text(if review.report.findings.len() == 1 {
                    crate::localization::text("lance.projects.export_scan_findings_one")
                } else {
                    crate::localization::format(
                        "lance.projects.export_scan_findings",
                        &[(
                            "count",
                            &crate::localization::count(review.report.findings.len()),
                        )],
                    )
                })
            });
            if !review.report.passed() {
                pane = pane
                    .child(resizable_pane(
                        "lance.projects.export_findings_label",
                        self.export_grid.as_ref(),
                        "lance.projects.export_no_findings",
                        140.0,
                        cx,
                    ))
                    .child(
                        Checkbox::new("projects-export-ack")
                            .label(crate::localization::text("lance.projects.export_ack_label"))
                            .checked(review.acknowledged)
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.set_export_acknowledged(*checked, cx);
                            })),
                    );
            }
        }
        pane.child(buttons).into_any_element()
    }
}

fn parameter_field(name: &str, connection: bool, control: AnyElement) -> AnyElement {
    let label = if connection {
        crate::localization::format("lance.projects.connection_parameter", &[("name", name)])
    } else {
        crate::localization::format("lance.projects.text_parameter", &[("name", name)])
    };
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(2.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::text_dim())
                .child(label),
        )
        .child(div().min_w(px(Theme::scaled(180.0))).child(control))
        .into_any_element()
}

fn string(text: impl Into<String>) -> CellValue {
    CellValue::String(text.into())
}

pub(super) fn scan_grid(
    report: &ArtifactScanReport,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if report.findings.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.projects.finding_kind_column", "Utf8"),
        column("lance.projects.finding_path_column", "Utf8"),
        column("lance.projects.finding_detail_column", "Utf8"),
    ];
    let rows = report
        .findings
        .iter()
        .map(|finding| {
            vec![
                string(crate::localization::text(scan_kind_key(finding.kind))),
                string(finding.path.clone()),
                string(finding.detail.clone()),
            ]
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

pub(super) fn bound_grid(
    report: &ProjectOpenReport,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if report.bound.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.projects.alias_column", "Utf8"),
        column("lance.projects.table_column", "Utf8"),
        column("lance.projects.version_column", "Int64"),
    ];
    let rows = report
        .bound
        .values()
        .map(|bound| {
            vec![
                string(bound.alias.clone()),
                string(bound.dataset.table.clone()),
                CellValue::I64(i64::try_from(bound.resolved_version).unwrap_or(i64::MAX)),
            ]
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

pub(super) fn missing_grid(
    report: &ProjectOpenReport,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if report.missing.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.projects.missing_kind_column", "Utf8"),
        column("lance.projects.missing_subject_column", "Utf8"),
        column("lance.projects.missing_detail_column", "Utf8"),
    ];
    let rows = report
        .missing
        .iter()
        .map(|missing| {
            let row = missing_row(missing);
            let detail = missing_detail_text(row.detail);
            vec![
                string(crate::localization::text(missing_kind_key(missing))),
                string(row.subject),
                string(detail),
            ]
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}
