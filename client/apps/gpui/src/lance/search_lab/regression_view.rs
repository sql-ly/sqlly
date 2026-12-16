//! Judged-query import (Judgments tab) and per-query regression deltas with
//! the Retrieval Detective drill-down (Metrics tab). File reads and parsing
//! run off the UI thread under their own operation state.

use crate::lance::view_support::{DisabledWhy as _, reason};
use std::path::PathBuf;

use gpui::{EventEmitter, Task};
use sqlly_retrieval::{
    DEFAULT_QRELS_MAX_BYTES, QrelsFormat, QrelsImportOptions, SearchRun, import_qrels,
};

use super::regression_model::{
    self, DeltaDirection, DeltaRow, DeltaSummary, IMPORT_FORMATS, ImportError, ImportReceipt,
};
use super::*;

/// Search Lab asks the table view to open Retrieval Detective on a query,
/// or to keep (pin) or release the lab's baseline search.
#[derive(Debug, Clone)]
pub enum SearchLabEvent {
    InvestigateQuery {
        run: Box<SearchRun>,
        expected_id: Option<String>,
    },
    PinBaseline(bool),
}

impl EventEmitter<SearchLabEvent> for SearchLabView {}

/// Import and delta state, kept together so the view holds one field.
pub(super) struct RegressionState {
    format: QrelsFormat,
    import_operation: OperationState,
    path_prompt: Option<Task<()>>,
    import_error: Option<ImportError>,
    receipt: Option<ImportReceipt>,
    /// (history index, candidate) the delta grid was built for.
    built_for: Option<(Option<usize>, Option<String>)>,
    summary: Option<DeltaSummary>,
    grid: Option<Entity<SqllyDataTable>>,
    drilldown_status: Option<&'static str>,
}

impl Default for RegressionState {
    fn default() -> Self {
        Self {
            format: QrelsFormat::JsonLines,
            import_operation: OperationState::default(),
            path_prompt: None,
            import_error: None,
            receipt: None,
            built_for: None,
            summary: None,
            grid: None,
            drilldown_status: None,
        }
    }
}

impl RegressionState {
    pub(super) fn shutdown(&mut self) {
        self.path_prompt = None;
        self.import_operation.close();
    }

    pub(super) fn cancel(&mut self) -> bool {
        self.import_operation.cancel()
    }

    pub(super) fn invalidate_delta_grid(&mut self) {
        self.built_for = None;
    }
}

fn format_key(format: QrelsFormat) -> &'static str {
    match format {
        QrelsFormat::JsonLines => "lance.search_lab.import_format_jsonl",
        QrelsFormat::Csv => "lance.search_lab.import_format_csv",
        QrelsFormat::Trec => "lance.search_lab.import_format_trec",
    }
}

fn direction_key(direction: DeltaDirection) -> &'static str {
    match direction {
        DeltaDirection::Improvement => "lance.search_lab.delta_improvement",
        DeltaDirection::Regression => "lance.search_lab.delta_regression",
    }
}

impl SearchLabView {
    fn choose_import_file(&mut self, cx: &mut Context<Self>) {
        self.regression.path_prompt = Some(op_host::pick_file(
            cx,
            "lance.search_lab.import_prompt",
            |this, path, cx| {
                this.regression.path_prompt = None;
                this.read_import(path, cx);
            },
        ));
    }

    /// Reads and parses the file off the UI thread, then merges on the UI
    /// thread. A bad line or unknown query keeps the suite unchanged.
    fn read_import(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.regression.import_error = None;
        self.regression.receipt = None;
        let format = self.regression.format;
        let shown = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.regression.import_operation,
            move |cancellation| async move {
                let text = match op_host::read_bounded_text(
                    &path,
                    DEFAULT_QRELS_MAX_BYTES as u64,
                    &cancellation,
                ) {
                    Ok(text) => text,
                    Err(op_host::BoundedReadError::Cancelled) => return Ok(None),
                    Err(op_host::BoundedReadError::TooLarge { max_bytes }) => {
                        return Err(ImportError::detail_error(
                            "lance.search_lab.import_too_large",
                            max_bytes.to_string(),
                        ));
                    }
                    Err(op_host::BoundedReadError::Io(error)) => {
                        return Err(ImportError::detail_error(
                            "lance.search_lab.import_read_failed",
                            format!("{}: {error}", path.display()),
                        ));
                    }
                    Err(op_host::BoundedReadError::InvalidUtf8(error)) => {
                        return Err(ImportError::detail_error(
                            "lance.search_lab.import_read_failed",
                            format!("{}: {error}", path.display()),
                        ));
                    }
                };
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                if let Some(error) = regression_model::unsupported_input(&text) {
                    return Err(error);
                }
                import_qrels(&text, format, &QrelsImportOptions::imported())
                    .map(Some)
                    .map_err(|error| regression_model::parse_failure(&error))
            },
            move |this, generation, result, cx| {
                let operation = &mut this.regression.import_operation;
                match result {
                    Ok(None) => {
                        operation.fail(generation, LanceErrorKind::Cancelled);
                    }
                    Ok(Some(import)) => {
                        if !operation.succeed(generation) {
                            return;
                        }
                        match regression_model::apply_import(&mut this.draft, &import, shown) {
                            Ok(receipt) => {
                                this.regression.receipt = Some(receipt);
                                this.rebuild_judgment_grid(cx);
                            }
                            Err(error) => this.regression.import_error = Some(error),
                        }
                    }
                    Err(error) => {
                        op_host::record_failure(
                            &mut this.regression.import_error,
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

    /// The import row shown above the Judgments grid.
    pub(super) fn render_suite_import(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.regression.import_operation.is_active();
        // A segmented toggle: the active format is a raised segment, not a
        // filled primary button.
        let this = cx.entity();
        let formats = crate::segmented::segmented_control(
            "search-lab-import-format",
            IMPORT_FORMATS
                .into_iter()
                .map(|format| (format, crate::localization::text(format_key(format)))),
            self.regression.format,
            move |format, _, app| {
                this.update(app, |this, cx| {
                    this.regression.format = format;
                    cx.notify();
                });
            },
        );
        let action = if busy {
            Button::new("search-lab-import-cancel")
                .label(crate::localization::text(
                    "lance.search_lab.import_cancel_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    if this.regression.cancel() {
                        cx.notify();
                    }
                }))
                .into_any_element()
        } else {
            Button::new("search-lab-import-judgments")
                .label(crate::localization::text("lance.search_lab.import_button"))
                .on_click(cx.listener(|this, _, _, cx| this.choose_import_file(cx)))
                .into_any_element()
        };
        let status = if busy {
            Some(status_line(
                "lance.search_lab.import_running",
                Theme::text_dim(),
            ))
        } else if let Some(error) = &self.regression.import_error {
            // Same size as the note and receipt lines around it.
            Some(
                div()
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .child(status_detail(
                        error.import_error_key(),
                        &error.detail(),
                        Theme::error(),
                    ))
                    .into_any_element(),
            )
        } else {
            self.regression.receipt.as_ref().map(|receipt| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        if receipt.queries == 1 {
                            "lance.search_lab.import_done_one_query"
                        } else {
                            "lance.search_lab.import_done"
                        },
                        &[
                            ("judgments", &crate::localization::count(receipt.judgments)),
                            ("queries", &crate::localization::count(receipt.queries)),
                            ("file", &receipt.file),
                        ],
                    ))
                    .into_any_element()
            })
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(6.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(div().text_size(px(Theme::font_size_ratio(0.85))).child(
                        crate::localization::text("lance.search_lab.import_format_label"),
                    ))
                    .child(crate::lance::view_support::whole_point_segments(formats))
                    .child(action),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("lance.search_lab.import_note")),
            )
            .children(status)
            .into_any_element()
    }

    fn sync_delta_grid(&mut self, cx: &mut Context<Self>) {
        let key = (
            self.history.selected_index(),
            self.selected_candidate.clone(),
        );
        if self.regression.built_for.as_ref() == Some(&key) {
            return;
        }
        self.regression.built_for = Some(key);
        self.regression.drilldown_status = None;
        self.regression.summary = self.history.selected().and_then(|result| {
            self.selected_candidate
                .as_deref()
                .and_then(|candidate| regression_model::delta_summary(result, candidate))
        });
        self.regression.grid = self
            .regression
            .summary
            .as_ref()
            .and_then(|summary| delta_grid(&summary.rows, cx));
    }

    fn investigate_selected_regression(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .regression
            .grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
            .and_then(|row| self.regression.summary.as_ref()?.rows.get(row).cloned());
        let Some(row) = selected else {
            self.regression.drilldown_status = Some("lance.search_lab.select_delta_first");
            cx.notify();
            return;
        };
        let drill = self.history.selected().and_then(|result| {
            let candidate = self.selected_candidate.as_deref()?;
            regression_model::drilldown(result, candidate, &row.query_id)
        });
        match drill {
            Some(drill) => {
                self.regression.drilldown_status = None;
                cx.emit(SearchLabEvent::InvestigateQuery {
                    run: Box::new(drill.run),
                    expected_id: drill.expected_id,
                });
            }
            None => {
                self.regression.drilldown_status = Some("lance.search_lab.drilldown_unavailable");
            }
        }
        cx.notify();
    }

    /// Largest per-query regressions and improvements under the metric grid.
    pub(super) fn render_query_deltas(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.sync_delta_grid(cx);
        let header = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(4.0)))
            .border_t_1()
            .border_color(Theme::border())
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .child(crate::localization::text("lance.search_lab.deltas_title")),
            )
            .child(
                Button::new("search-lab-investigate-regression")
                    .disabled_why(reason(
                        self.regression.grid.is_none(),
                        "lance.disabled_reason.search_lab_no_regressions",
                    ))
                    .label(crate::localization::text(
                        "lance.search_lab.investigate_button",
                    ))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.investigate_selected_regression(cx)),
                    ),
            );
        let note = self.regression.summary.as_ref().map(|summary| {
            let metric = metric_text(&summary.metric);
            let unchanged = summary.unchanged.to_string();
            let not_comparable = summary.not_comparable.to_string();
            div()
                .px(px(Theme::scaled(12.0)))
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::text_dim())
                .child(crate::localization::format(
                    "lance.search_lab.deltas_note",
                    &[
                        ("metric", &metric),
                        ("unchanged", &unchanged),
                        ("not_comparable", &not_comparable),
                    ],
                ))
                .into_any_element()
        });
        // The panel sits in the Results page's scrolling column, so it takes
        // its rows' height: a flexing, zero-minimum panel there collapsed to
        // nothing and the next heading painted over this one.
        let body = match (&self.regression.summary, &self.regression.grid) {
            (_, Some(grid)) => {
                let height =
                    crate::lance::view_support::content_height(grid, Theme::scaled(320.0), cx);
                div()
                    .h(px(height))
                    .px(px(Theme::scaled(12.0)))
                    .child(crate::lance::view_support::filling_grid(grid))
                    .into_any_element()
            }
            (Some(_), None) => self.render_empty("lance.search_lab.deltas_none"),
            (None, None) => self.render_empty("lance.search_lab.deltas_unavailable"),
        };
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .child(header)
            .children(note)
            .children(self.drilldown_status_line())
            .child(body)
            .into_any_element()
    }

    fn drilldown_status_line(&self) -> Option<AnyElement> {
        self.regression
            .drilldown_status
            .map(|key| status_line(key, Theme::text_dim()))
    }
}

fn delta_grid(rows: &[DeltaRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.search_lab.delta_direction_column", "Utf8"),
        column("lance.search_lab.delta_rank_column", "UInt64"),
        column("lance.search_lab.query_column_delta", "Utf8"),
        column("lance.search_lab.delta_change_column", "Float64"),
        column("lance.search_lab.delta_baseline_column", "Float64"),
        column("lance.search_lab.delta_candidate_column", "Float64"),
        column("lance.search_lab.delta_coverage_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::String(crate::localization::text(direction_key(row.direction))),
                CellValue::I64(row.rank as i64),
                CellValue::String(crate::lance::retrieval_backend::query_display_name(
                    &row.query_id,
                )),
                CellValue::F64(row.delta),
                CellValue::F64(row.baseline),
                CellValue::F64(row.candidate),
                CellValue::String(crate::localization::text(if row.incomplete {
                    "lance.search_lab.delta_incomplete"
                } else {
                    "lance.search_lab.delta_complete"
                })),
            ]
        })
        .collect();
    let grid = build_result_grid(&ToolQuerySet { columns, rows }, cx)?;
    // Change, baseline and candidate are quality metrics: four decimals,
    // as the summary text and the Results grid show them.
    crate::lance::view_support::score_columns(&grid, &[3, 4, 5], cx);
    Some(grid)
}
