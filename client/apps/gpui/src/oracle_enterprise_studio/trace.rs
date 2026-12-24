//! The studio's trace analyzer: opens an Oracle 10046 trace file from this
//! machine and shows where its time went. Needs no server.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div, prelude::*, px,
};
use gpui_component::button::Button;
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::oracle_trace::{
    CursorTraceSummary, MAX_TRACE_BYTES, TraceReadError, TraceReport, WaitSummary,
    read_oracle_10046_trace_file,
};

use crate::localization::{format, text};
use crate::theme::Theme;
use crate::tool_dialog::ToolQuerySet;

/// Rows one of the grids shows, the most expensive first.
const MAX_ROWS: usize = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Summary,
    Statements,
    Waits,
    StatementWaits,
    PlanSteps,
}

impl Section {
    const ALL: [Self; 5] = [
        Self::Summary,
        Self::Statements,
        Self::Waits,
        Self::StatementWaits,
        Self::PlanSteps,
    ];

    fn label(self) -> String {
        match self {
            Self::Summary => text("oracle_studio.trace.sections.summary"),
            Self::Statements => text("oracle_studio.trace.sections.statements"),
            Self::Waits => text("oracle_studio.trace.sections.waits"),
            Self::StatementWaits => text("oracle_studio.trace.sections.statement_waits"),
            Self::PlanSteps => text("oracle_studio.trace.sections.plan_steps"),
        }
    }
}

enum State {
    Empty,
    Reading,
    Failed(TraceReadError),
    Loaded(Arc<TraceReport>),
}

/// Tells the background read to stop once nobody waits for it.
struct ReadGuard(Arc<AtomicBool>);

impl Drop for ReadGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(super) struct TraceView {
    path: Option<PathBuf>,
    state: State,
    section: Section,
    grid: Option<Entity<SqllyDataTable>>,
    /// Rows left out of the grid by [`MAX_ROWS`].
    total_rows: usize,
    chrome_revision: u64,
    generation: u64,
    reading: Option<ReadGuard>,
}

fn string_column(name: String) -> ResultColumn {
    ResultColumn {
        name,
        data_type: "varchar".into(),
        nullable: true,
    }
}

fn number_column(name: String, data_type: &str) -> ResultColumn {
    ResultColumn {
        name,
        data_type: data_type.into(),
        nullable: true,
    }
}

fn count(value: u64) -> CellValue {
    CellValue::I64(i64::try_from(value).unwrap_or(i64::MAX))
}

fn millis(us: u64) -> CellValue {
    CellValue::F64(us as f64 / 1000.0)
}

fn statement_text(cursor: &CursorTraceSummary) -> String {
    if cursor.sql_text.is_empty() {
        text("oracle_studio.trace.unknown_statement")
    } else {
        cursor
            .sql_text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn statement_id(cursor: &CursorTraceSummary) -> CellValue {
    CellValue::String(
        cursor
            .sql_id
            .clone()
            .unwrap_or_else(|| format!("#{}", cursor.cursor_id)),
    )
}

fn wait_columns() -> Vec<ResultColumn> {
    vec![
        string_column(text("oracle_studio.trace.columns.wait_event")),
        number_column(text("oracle_studio.trace.columns.wait_count"), "bigint"),
        number_column(text("oracle_studio.trace.columns.wait_total_ms"), "float"),
        number_column(text("oracle_studio.trace.columns.wait_average_ms"), "float"),
        number_column(text("oracle_studio.trace.columns.wait_max_ms"), "float"),
    ]
}

fn wait_cells(wait: &WaitSummary) -> Vec<CellValue> {
    vec![
        CellValue::String(wait.event.clone()),
        count(wait.count),
        millis(wait.elapsed_us),
        CellValue::F64(wait.elapsed_us as f64 / 1000.0 / wait.count.max(1) as f64),
        millis(wait.max_us),
    ]
}

fn summary_set(report: &TraceReport) -> ToolQuerySet {
    let sum = |of: fn(&CursorTraceSummary) -> u64| {
        report
            .cursors
            .iter()
            .fold(0u64, |total, cursor| total.saturating_add(of(cursor)))
    };
    let waited = report
        .global_waits
        .iter()
        .fold(0u64, |total, wait| total.saturating_add(wait.elapsed_us));
    let ms = |us: u64| format!("{:.3}", us as f64 / 1000.0);
    let rows = [
        (
            text("oracle_studio.trace.summary.duration_ms"),
            ms(report.duration_us),
        ),
        (
            text("oracle_studio.trace.summary.elapsed_ms"),
            ms(report.total_elapsed_us),
        ),
        (
            text("oracle_studio.trace.summary.cpu_ms"),
            ms(report.total_cpu_us),
        ),
        (
            text("oracle_studio.trace.summary.recursive_elapsed_ms"),
            ms(report.recursive_elapsed_us),
        ),
        (
            text("oracle_studio.trace.summary.recursive_cpu_ms"),
            ms(report.recursive_cpu_us),
        ),
        (text("oracle_studio.trace.summary.waited_ms"), ms(waited)),
        (
            text("oracle_studio.trace.summary.statements"),
            report.cursors.len().to_string(),
        ),
        (
            text("oracle_studio.trace.summary.executions"),
            sum(|c| c.exec.count).to_string(),
        ),
        (
            text("oracle_studio.trace.summary.errors"),
            report.errors.to_string(),
        ),
        (
            text("oracle_studio.trace.summary.disk_reads"),
            sum(CursorTraceSummary::total_disk_reads).to_string(),
        ),
        (
            text("oracle_studio.trace.summary.logical_reads"),
            sum(CursorTraceSummary::total_logical_reads).to_string(),
        ),
    ];
    ToolQuerySet {
        columns: vec![
            string_column(text("oracle_studio.trace.columns.measure")),
            string_column(text("oracle_studio.trace.columns.measure_value")),
        ],
        rows: rows
            .into_iter()
            .map(|(name, value)| vec![CellValue::String(name), CellValue::String(value)])
            .collect(),
    }
}

fn statement_set(report: &TraceReport) -> ToolQuerySet {
    let float = |name| number_column(name, "float");
    let int = |name| number_column(name, "bigint");
    ToolQuerySet {
        columns: vec![
            string_column(text("oracle_studio.trace.columns.sql_id")),
            string_column(text("oracle_studio.trace.columns.statement")),
            float(text("oracle_studio.trace.columns.elapsed_ms")),
            float(text("oracle_studio.trace.columns.cpu_ms")),
            int(text("oracle_studio.trace.columns.parses")),
            float(text("oracle_studio.trace.columns.parse_ms")),
            int(text("oracle_studio.trace.columns.executions")),
            float(text("oracle_studio.trace.columns.execute_ms")),
            int(text("oracle_studio.trace.columns.fetches")),
            float(text("oracle_studio.trace.columns.fetch_ms")),
            int(text("oracle_studio.trace.columns.rows")),
            int(text("oracle_studio.trace.columns.disk_reads")),
            int(text("oracle_studio.trace.columns.logical_reads")),
            string_column(text("oracle_studio.trace.columns.top_wait")),
            int(text("oracle_studio.trace.columns.depth")),
        ],
        rows: report
            .cursors
            .iter()
            .take(MAX_ROWS)
            .map(|c| {
                vec![
                    statement_id(c),
                    CellValue::String(statement_text(c)),
                    millis(c.total_elapsed_us()),
                    millis(c.total_cpu_us()),
                    count(c.parse.count),
                    millis(c.parse.elapsed_us),
                    count(c.exec.count),
                    millis(c.exec.elapsed_us),
                    count(c.fetch.count),
                    millis(c.fetch.elapsed_us),
                    count(c.parse.rows + c.exec.rows + c.fetch.rows),
                    count(c.total_disk_reads()),
                    count(c.total_logical_reads()),
                    c.waits
                        .first()
                        .map_or(CellValue::Null, |w| CellValue::String(w.event.clone())),
                    CellValue::I64(i64::from(c.depth)),
                ]
            })
            .collect(),
    }
}

fn waits_set(report: &TraceReport) -> ToolQuerySet {
    ToolQuerySet {
        columns: wait_columns(),
        rows: report.global_waits.iter().map(wait_cells).collect(),
    }
}

fn statement_waits_set(report: &TraceReport) -> ToolQuerySet {
    let mut columns = vec![
        string_column(text("oracle_studio.trace.columns.sql_id")),
        string_column(text("oracle_studio.trace.columns.statement")),
    ];
    columns.extend(wait_columns());
    ToolQuerySet {
        columns,
        rows: report
            .cursors
            .iter()
            .flat_map(|c| c.waits.iter().map(move |w| (c, w)))
            .take(MAX_ROWS)
            .map(|(c, w)| {
                let mut row = vec![statement_id(c), CellValue::String(statement_text(c))];
                row.extend(wait_cells(w));
                row
            })
            .collect(),
    }
}

fn plan_set(report: &TraceReport) -> ToolQuerySet {
    ToolQuerySet {
        columns: vec![
            string_column(text("oracle_studio.trace.columns.sql_id")),
            number_column(text("oracle_studio.trace.columns.step_id"), "int"),
            number_column(text("oracle_studio.trace.columns.step_parent"), "int"),
            string_column(text("oracle_studio.trace.columns.step_operation")),
            number_column(text("oracle_studio.trace.columns.step_rows"), "bigint"),
            number_column(text("oracle_studio.trace.columns.step_ms"), "float"),
            number_column(text("oracle_studio.trace.columns.step_disk"), "bigint"),
            number_column(text("oracle_studio.trace.columns.step_gets"), "bigint"),
        ],
        rows: report
            .cursors
            .iter()
            .flat_map(|c| c.plan_lines.iter().map(move |line| (c, line)))
            .take(MAX_ROWS)
            .map(|(c, line)| {
                vec![
                    statement_id(c),
                    CellValue::I64(i64::from(line.id)),
                    CellValue::I64(i64::from(line.parent_id)),
                    CellValue::String(line.operation.clone()),
                    count(line.rows),
                    millis(line.elapsed_us),
                    count(line.disk_reads),
                    count(line.consistent_gets),
                ]
            })
            .collect(),
    }
}

fn section_rows(section: Section, report: &TraceReport) -> usize {
    match section {
        Section::Statements => report.cursors.len(),
        Section::StatementWaits => report.cursors.iter().map(|c| c.waits.len()).sum(),
        Section::PlanSteps => report.cursors.iter().map(|c| c.plan_lines.len()).sum(),
        Section::Summary | Section::Waits => 0,
    }
}

fn section_set(section: Section, report: &TraceReport) -> ToolQuerySet {
    match section {
        Section::Summary => summary_set(report),
        Section::Statements => statement_set(report),
        Section::Waits => waits_set(report),
        Section::StatementWaits => statement_waits_set(report),
        Section::PlanSteps => plan_set(report),
    }
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn error_text(error: &TraceReadError, path: &Path) -> String {
    let path = path.display().to_string();
    match error {
        TraceReadError::Empty => format("oracle_studio.trace.errors.empty", &[("path", &path)]),
        TraceReadError::NotATrace => {
            format("oracle_studio.trace.errors.not_a_trace", &[("path", &path)])
        }
        TraceReadError::NoSqlEvents => format(
            "oracle_studio.trace.errors.no_sql_events",
            &[("path", &path)],
        ),
        TraceReadError::TooLarge { bytes } => format(
            "oracle_studio.trace.errors.too_large",
            &[
                ("path", &path),
                ("size", &gigabytes(*bytes)),
                ("limit", &gigabytes(MAX_TRACE_BYTES)),
            ],
        ),
        TraceReadError::Cancelled => text("oracle_studio.trace.errors.cancelled"),
        TraceReadError::Io(error) => format(
            "oracle_studio.trace.errors.read_failed",
            &[("path", &path), ("error", error)],
        ),
    }
}

impl TraceView {
    pub(super) fn new() -> Self {
        Self {
            path: None,
            state: State::Empty,
            section: Section::Summary,
            grid: None,
            total_rows: 0,
            chrome_revision: 0,
            generation: 0,
            reading: None,
        }
    }

    fn pick_file(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(text("oracle_studio.trace.open_prompt").into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| this.open(path, cx)).ok();
        })
        .detach();
    }

    /// Read and analyze `path` in the background, replacing whatever is shown.
    fn open(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let stop = Arc::new(AtomicBool::new(false));
        self.reading = Some(ReadGuard(stop.clone()));
        self.path = Some(path.clone());
        self.state = State::Reading;
        self.grid = None;
        self.total_rows = 0;
        let read = cx.background_spawn(async move {
            read_oracle_10046_trace_file(&path, || stop.load(Ordering::Relaxed))
        });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.reading = None;
                this.state = match result {
                    Ok(report) => State::Loaded(Arc::new(report)),
                    Err(error) => State::Failed(error),
                };
                this.rebuild_grid(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn select(&mut self, section: Section, cx: &mut Context<Self>) {
        if self.section != section {
            self.section = section;
            self.rebuild_grid(cx);
            cx.notify();
        }
    }

    fn rebuild_grid(&mut self, cx: &mut Context<Self>) {
        self.chrome_revision = crate::localization::chrome_revision();
        self.grid = None;
        self.total_rows = 0;
        if let State::Loaded(report) = &self.state {
            let set = section_set(self.section, report);
            self.total_rows = section_rows(self.section, report).max(set.rows.len());
            if !set.rows.is_empty() {
                self.grid = crate::tool_dialog::build_result_grid(&set, cx);
            }
        }
    }

    fn message(&self) -> Option<(bool, String)> {
        let path = self.path.clone().unwrap_or_default();
        match &self.state {
            State::Empty => Some((false, text("oracle_studio.trace.intro"))),
            State::Reading => Some((
                false,
                format(
                    "oracle_studio.trace.reading",
                    &[("path", &path.display().to_string())],
                ),
            )),
            State::Failed(error) => Some((true, error_text(error, &path))),
            State::Loaded(_) if self.grid.is_none() => {
                Some((false, text("oracle_studio.trace.empty_section")))
            }
            State::Loaded(_) => None,
        }
    }
}

impl Render for TraceView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.grid.is_some() && self.chrome_revision != crate::localization::chrome_revision() {
            self.rebuild_grid(cx);
        }
        let s = Theme::scaled;
        let report = match &self.state {
            State::Loaded(report) => Some(report.clone()),
            _ => None,
        };
        let file = report
            .as_ref()
            .and(self.path.as_ref())
            .map(|path| path.display().to_string());
        let sections = report.is_some().then(|| {
            div().flex().flex_wrap().gap(px(s(4.0))).children(
                Section::ALL.into_iter().enumerate().map(|(idx, section)| {
                    div()
                        .id(("ora-trace-section", idx))
                        .cursor_pointer()
                        .px(px(s(8.0)))
                        .py(px(s(3.0)))
                        .rounded(px(s(4.0)))
                        .border_1()
                        .border_color(if section == self.section {
                            Theme::accent()
                        } else {
                            Theme::border()
                        })
                        .child(section.label())
                        .on_click(cx.listener(move |this, _, _, cx| this.select(section, cx)))
                }),
            )
        });

        div()
            .debug_selector(|| "ora-trace-view".into())
            .size_full()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .text_size(px(Theme::font_size_ratio(0.9)))
            .text_color(Theme::text())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("ora-trace-open")
                            .label(text("oracle_studio.trace.open_file"))
                            .on_click(cx.listener(|this, _, _, cx| this.pick_file(cx))),
                    )
                    .children(file.map(|file| div().text_color(Theme::text_dim()).child(file))),
            )
            .children(sections)
            .when(report.is_some_and(|r| r.truncated), |view| {
                view.child(
                    div()
                        .text_color(Theme::error())
                        .child(text("oracle_studio.trace.truncated")),
                )
            })
            .when(self.total_rows > MAX_ROWS, |view| {
                view.child(div().text_color(Theme::text_dim()).child(format(
                    "oracle_studio.trace.row_limit",
                    &[
                        ("shown", &MAX_ROWS.to_string()),
                        ("total", &self.total_rows.to_string()),
                    ],
                )))
            })
            .children(self.message().map(|(failed, message)| {
                div()
                    .text_color(if failed {
                        Theme::error()
                    } else {
                        Theme::text_dim()
                    })
                    .child(message)
            }))
            .children(
                self.grid
                    .clone()
                    .map(|grid| div().flex_1().min_h(px(0.0)).overflow_hidden().child(grid)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "Trace file /x/FREE_ora_1.trc
PARSING IN CURSOR #7 len=20 dep=0 uid=1 oct=3 lid=1 tim=100 hv=1 ad='0' sqlid='abc'
select *
  from orders
END OF STMT
PARSE #7:c=10,e=1500,p=0,cr=2,cu=0,mis=1,r=0,dep=0,og=1,tim=200
WAIT #7: nam='db file sequential read' ela= 4000 file#=1 tim=300
FETCH #7:c=20,e=6000,p=1,cr=3,cu=0,mis=0,r=9,dep=0,og=1,tim=400
STAT #7 id=1 cnt=9 pid=0 pos=1 obj=5 op='TABLE ACCESS FULL ORDERS (cr=3 pr=1 pw=0 time=5900 us)'
";

    fn write(name: &str, content: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        std::fs::write(&path, content).expect("write trace");
        (dir, path)
    }

    #[test]
    fn every_failure_reads_as_a_sentence_about_the_file() {
        let path = Path::new("a.trc");
        for error in [
            TraceReadError::Empty,
            TraceReadError::NotATrace,
            TraceReadError::NoSqlEvents,
            TraceReadError::TooLarge {
                bytes: 3 * MAX_TRACE_BYTES,
            },
            TraceReadError::Io("denied".into()),
        ] {
            let message = error_text(&error, path);
            assert!(message.contains("a.trc"), "{message}");
            assert!(!message.contains('{'), "{message}");
        }
    }

    #[gpui::test]
    async fn a_trace_file_opens_into_grids_without_a_server(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let (view, cx) = cx.add_window_view(|_, _| TraceView::new());
        cx.simulate_resize(gpui::size(px(900.0), px(600.0)));
        let (_dir, path) = write("good.trc", TRACE.as_bytes());
        view.update(cx, |view, cx| view.open(path, cx));
        cx.run_until_parked();
        for (section, rows) in [
            (Section::Summary, 11),
            (Section::Statements, 1),
            (Section::Waits, 1),
            (Section::StatementWaits, 1),
            (Section::PlanSteps, 1),
        ] {
            view.update(cx, |view, cx| view.select(section, cx));
            cx.run_until_parked();
            view.read_with(cx, |view, cx| {
                assert!(view.message().is_none());
                let State::Loaded(report) = &view.state else {
                    panic!("loaded");
                };
                let set = section_set(section, report);
                assert_eq!(set.rows.len(), rows, "{section:?}");
                assert!(set.rows.iter().all(|row| row.len() == set.columns.len()));
                let grid = view.grid.as_ref().expect("grid");
                crate::tool_dialog::assert_grid_shows_rows(grid, 1, "trace section", cx);
            });
        }

        let (_dir, path) = write("notes.txt", b"hello");
        view.update(cx, |view, cx| view.open(path, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(matches!(
                view.state,
                State::Failed(TraceReadError::NotATrace)
            ));
            assert!(view.grid.is_none());
            assert!(view.message().is_some_and(|(failed, _)| failed));
        });
    }
}
