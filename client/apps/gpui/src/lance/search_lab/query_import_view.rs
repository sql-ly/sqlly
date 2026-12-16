//! "Import queries…" in the Setup tab: reads a JSON Lines query file off
//! the UI thread, adds every valid line with its own ID, and reports the
//! lines it skipped.

use std::path::PathBuf;

use gpui::Task;

use super::query_import_model::{
    LineIssue, MAX_QUERY_IMPORT_BYTES, ParsedQueryLine, QueryImportReport, RejectedLine,
    parse_query_lines,
};
use super::regression_model::ImportError;
use super::*;

/// How many skipped lines the status names before "…".
const MAX_NAMED_REJECTED_LINES: usize = 5;

#[derive(Default)]
pub(super) struct QueryImportState {
    operation: OperationState,
    path_prompt: Option<Task<()>>,
    error: Option<ImportError>,
    /// The last import's outcome and the file name it came from.
    report: Option<(QueryImportReport, String)>,
}

impl QueryImportState {
    pub(super) fn shutdown(&mut self) {
        self.path_prompt = None;
        self.operation.close();
    }

    pub(super) fn cancel(&mut self) -> bool {
        self.operation.cancel()
    }

    pub(super) fn is_active(&self) -> bool {
        self.operation.is_active()
    }
}

fn issue_text(issue: &LineIssue) -> String {
    match issue {
        LineIssue::Json(detail) => crate::localization::format(
            "lance.search_lab.query_import_issue_json",
            &[("detail", detail)],
        ),
        LineIssue::MissingId => {
            crate::localization::text("lance.search_lab.query_import_issue_missing_id")
        }
        LineIssue::UnknownMode(mode) => crate::localization::format(
            "lance.search_lab.query_import_issue_unknown_mode",
            &[("mode", mode)],
        ),
        LineIssue::MissingInput => {
            crate::localization::text("lance.search_lab.query_import_issue_missing_input")
        }
        LineIssue::Lab(validation) => lab_validation_message(validation),
    }
}

/// "line 8: …; line 9: …" for the first few skipped lines.
pub(super) fn rejected_lines_text(rejected: &[RejectedLine]) -> String {
    let mut text = rejected
        .iter()
        .take(MAX_NAMED_REJECTED_LINES)
        .map(|line| {
            crate::localization::format(
                "lance.search_lab.query_import_line",
                &[
                    ("line", &line.line.to_string()),
                    ("reason", &issue_text(&line.issue)),
                ],
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    if rejected.len() > MAX_NAMED_REJECTED_LINES {
        text.push_str("; …");
    }
    text
}

impl SearchLabView {
    pub(super) fn choose_query_import_file(&mut self, cx: &mut Context<Self>) {
        self.query_import.path_prompt = Some(op_host::pick_file(
            cx,
            "lance.search_lab.query_import_prompt",
            |this, path, cx| {
                this.query_import.path_prompt = None;
                this.read_query_import(path, cx);
            },
        ));
    }

    /// Reads and parses the file off the UI thread, then merges the already-parsed
    /// queries into the draft on the UI thread.
    fn read_query_import(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.query_import.error = None;
        self.query_import.report = None;
        let shown = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.query_import.operation,
            move |cancellation| async move {
                let text = match op_host::read_bounded_text(
                    &path,
                    MAX_QUERY_IMPORT_BYTES,
                    &cancellation,
                ) {
                    Ok(text) => text,
                    Err(op_host::BoundedReadError::Cancelled) => return Ok(None),
                    Err(op_host::BoundedReadError::TooLarge { max_bytes }) => {
                        return Err(ImportError::detail_error(
                            "lance.search_lab.query_import_too_large",
                            max_bytes.to_string(),
                        ));
                    }
                    Err(op_host::BoundedReadError::Io(error)) => {
                        return Err(ImportError::detail_error(
                            "lance.search_lab.query_import_read_failed",
                            format!("{}: {error}", path.display()),
                        ));
                    }
                    Err(op_host::BoundedReadError::InvalidUtf8(error)) => {
                        return Err(ImportError::detail_error(
                            "lance.search_lab.query_import_read_failed",
                            format!("{}: {error}", path.display()),
                        ));
                    }
                };
                Ok(parse_query_lines(&text, &cancellation))
            },
            move |this,
                  generation,
                  result: Result<Option<Vec<ParsedQueryLine>>, ImportError>,
                  cx| {
                let operation = &mut this.query_import.operation;
                match result {
                    Ok(None) => {
                        operation.fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(parsed)) => {
                        if !operation.succeed(generation) {
                            return;
                        }
                        let report = this.draft.apply_parsed_queries(parsed);
                        if let Some(last) = report.added.last() {
                            this.setup_query = Some(last.as_str().to_owned());
                            this.validation = None;
                            this.judgment_status = None;
                            this.controls_dirty = true;
                            this.rebuild_judgment_grid(cx);
                        }
                        this.query_import.report = Some((report, shown));
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.query_import.error,
                            operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    /// The Import queries… button (or Cancel while reading).
    pub(super) fn render_query_import_button(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.query_import.is_active() {
            Button::new("search-lab-query-import-cancel")
                .label(crate::localization::text(
                    "lance.search_lab.query_import_cancel_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    if this.query_import.cancel() {
                        cx.notify();
                    }
                }))
                .into_any_element()
        } else {
            Button::new("search-lab-query-import")
                .label(crate::localization::text(
                    "lance.search_lab.query_import_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.choose_query_import_file(cx)))
                .into_any_element()
        }
    }

    /// The import note, then the running line, error, or last report.
    pub(super) fn render_query_import_status(&self) -> Vec<AnyElement> {
        let small = |color: gpui::Hsla, text: String| {
            div()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        let mut lines = vec![small(
            Theme::text_dim(),
            crate::localization::text("lance.search_lab.query_import_note"),
        )];
        if self.query_import.is_active() {
            lines.push(small(
                Theme::text_dim(),
                crate::localization::text("lance.search_lab.query_import_running"),
            ));
        } else if let Some(error) = &self.query_import.error {
            lines.push(
                div()
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .child(status_detail(
                        error.import_error_key(),
                        &error.detail(),
                        Theme::error(),
                    ))
                    .into_any_element(),
            );
        } else if let Some((report, file)) = &self.query_import.report {
            let added = report.added.len();
            lines.push(small(
                Theme::text_dim(),
                crate::localization::format(
                    if added == 1 {
                        "lance.search_lab.query_import_done_one"
                    } else {
                        "lance.search_lab.query_import_done"
                    },
                    &[
                        ("added", &crate::localization::count(added)),
                        ("file", file),
                    ],
                ),
            ));
            if !report.rejected.is_empty() {
                lines.push(small(
                    Theme::warning(),
                    crate::localization::format(
                        "lance.search_lab.query_import_rejected",
                        &[
                            (
                                "rejected",
                                &crate::localization::count(report.rejected.len()),
                            ),
                            ("lines", &rejected_lines_text(&report.rejected)),
                        ],
                    ),
                ));
            }
        }
        lines
    }
}
