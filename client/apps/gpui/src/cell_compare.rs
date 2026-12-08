//! Compare Cells: a line diff of two result-grid cell values.
//!
//! The pure part ([`compare_values`]) pretty-prints a JSON or XML pair with
//! the value viewer's printer so the diff follows the document structure
//! rather than one long line, then runs the history panel's line diff. The
//! window only paints the numbered lines it returns.

use gpui::{
    App, Bounds, Context, IntoElement, Render, SharedString, Styled, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, prelude::*, px, size, uniform_list,
};

use crate::line_diff::{DIFF_LINE_CAP, DiffKind, diff_lines_capped};
use crate::structured_data::{StructuredDataKind, detect, pretty_print};
use crate::theme::Theme;

/// One diff line with its line number on each side (`None` on the side
/// that does not have it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComparedLine {
    pub kind: DiffKind,
    pub left_number: Option<usize>,
    pub right_number: Option<usize>,
    pub text: String,
}

/// The diff of two cell values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellComparison {
    /// `Some(Json)` / `Some(Xml)` when both values were pretty-printed
    /// before diffing; `None` when they were compared as written.
    pub pretty: Option<StructuredDataKind>,
    pub lines: Vec<ComparedLine>,
    /// Either value had more than [`DIFF_LINE_CAP`] lines; only the first
    /// ones were compared.
    pub truncated: bool,
}

impl CellComparison {
    pub fn identical(&self) -> bool {
        self.lines.iter().all(|line| line.kind == DiffKind::Same)
    }
}

/// The two texts the diff runs over: both pretty-printed when both parse as
/// JSON, or both as XML; otherwise exactly as given. A JSON value against a
/// non-JSON one is not reformatted, so the diff never hides how the two
/// values were actually written.
pub fn normalize_pair(left: &str, right: &str) -> (String, String, Option<StructuredDataKind>) {
    match (detect(left), detect(right)) {
        (Some(StructuredDataKind::Json), Some(StructuredDataKind::Json)) => (
            pretty_print(left, StructuredDataKind::Json),
            pretty_print(right, StructuredDataKind::Json),
            Some(StructuredDataKind::Json),
        ),
        (Some(StructuredDataKind::Xml), Some(StructuredDataKind::Xml)) => (
            pretty_print(left, StructuredDataKind::Xml),
            pretty_print(right, StructuredDataKind::Xml),
            Some(StructuredDataKind::Xml),
        ),
        _ => (left.to_string(), right.to_string(), None),
    }
}

/// Normalize the pair (see [`normalize_pair`]) and diff it line by line,
/// `left` as the old side.
pub fn compare_values(left: &str, right: &str) -> CellComparison {
    let (left, right, pretty) = normalize_pair(left, right);
    let diff = diff_lines_capped(&left, &right, DIFF_LINE_CAP);
    let (mut left_no, mut right_no) = (0usize, 0usize);
    let lines = diff
        .lines
        .into_iter()
        .map(|line| {
            let (l, r) = match line.kind {
                DiffKind::Same => {
                    left_no += 1;
                    right_no += 1;
                    (Some(left_no), Some(right_no))
                }
                DiffKind::Removed => {
                    left_no += 1;
                    (Some(left_no), None)
                }
                DiffKind::Added => {
                    right_no += 1;
                    (None, Some(right_no))
                }
            };
            ComparedLine {
                kind: line.kind,
                left_number: l,
                right_number: r,
                text: line.text,
            }
        })
        .collect();
    CellComparison {
        pretty,
        lines,
        truncated: diff.truncated,
    }
}

/// Where a compared value came from, for the window's header.
#[derive(Clone, Debug)]
pub struct ComparedCell {
    pub column_name: String,
    /// 1-based row number as the grid shows it.
    pub row_number: usize,
    pub text: String,
}

struct CellCompareView {
    left: ComparedCell,
    right: ComparedCell,
    comparison: CellComparison,
    /// The comparison's lines, shared with the list's row builder so a
    /// repaint does not copy them.
    lines: std::rc::Rc<[ComparedLine]>,
}

/// Open the Compare Cells window for two values.
pub fn open_cell_compare(left: ComparedCell, right: ComparedCell, cx: &mut App) {
    let comparison = compare_values(&left.text, &right.text);
    let title = crate::localization::text("results.cell_compare.window_title");
    let bounds = Bounds::centered(None, size(px(820.), px(600.)), cx);
    let _ = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(SharedString::from(title)),
                ..Default::default()
            }),
            app_id: Some(crate::about::APP_ID.into()),
            is_resizable: true,
            ..Default::default()
        },
        move |window, cx| {
            let lines = comparison.lines.clone().into();
            let view = cx.new(|_| CellCompareView {
                left,
                right,
                comparison,
                lines,
            });
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        },
    );
}

fn side_label(key: &str, cell: &ComparedCell) -> String {
    crate::localization::format(
        key,
        &[
            ("column_name", &cell.column_name),
            ("row_number", &cell.row_number.to_string()),
        ],
    )
}

impl Render for CellCompareView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let mut notes = Vec::new();
        if let Some(kind) = self.comparison.pretty {
            notes.push(crate::localization::text(match kind {
                StructuredDataKind::Xml => "results.cell_compare.pretty_xml",
                _ => "results.cell_compare.pretty_json",
            }));
        }
        if self.comparison.identical() {
            notes.push(crate::localization::text("results.cell_compare.identical"));
        }
        if self.comparison.truncated {
            notes.push(crate::localization::format(
                "results.cell_compare.truncated",
                &[("line_count", &DIFF_LINE_CAP.to_string())],
            ));
        }
        let header = div()
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .px(px(s(12.0)))
            .py(px(s(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .text_size(px(Theme::font_size()))
            .child(
                div()
                    .text_color(Theme::error())
                    .child(side_label("results.cell_compare.left_label", &self.left)),
            )
            .child(
                div()
                    .text_color(Theme::success())
                    .child(side_label("results.cell_compare.right_label", &self.right)),
            )
            .children(notes.into_iter().map(|note| {
                div()
                    .text_color(Theme::text_dim())
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .child(note)
            }));

        let lines = self.lines.clone();
        let digits = lines
            .iter()
            .filter_map(|l| l.left_number.max(l.right_number))
            .max()
            .unwrap_or(1)
            .to_string()
            .len();
        let row_height = px(Theme::font_size() * 1.5);
        let gutter = px(s(10.0 * digits as f32 + 8.0));
        let list = uniform_list(
            "cell-compare-lines",
            lines.len(),
            cx.processor(move |_this, range: std::ops::Range<usize>, _window, _cx| {
                range
                    .filter_map(|ix| lines.get(ix).map(|line| (ix, line)))
                    .map(|(ix, line)| {
                        let (marker, bg, fg) = match line.kind {
                            DiffKind::Same => (" ", None, Theme::text()),
                            DiffKind::Removed => {
                                ("−", Some(Theme::error().opacity(0.14)), Theme::text())
                            }
                            DiffKind::Added => {
                                ("+", Some(Theme::success().opacity(0.14)), Theme::text())
                            }
                        };
                        let number = |n: Option<usize>| {
                            div()
                                .w(gutter)
                                .flex_none()
                                .text_right()
                                .pr(px(6.0))
                                .text_color(Theme::text_dim())
                                .child(n.map(|n| n.to_string()).unwrap_or_default())
                        };
                        div()
                            .id(("cell-compare-line", ix))
                            .h(row_height)
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .whitespace_nowrap()
                            .when_some(bg, |d, bg| d.bg(bg))
                            .child(number(line.left_number))
                            .child(number(line.right_number))
                            .child(
                                div()
                                    .w(px(14.0))
                                    .flex_none()
                                    .text_color(Theme::text_dim())
                                    .child(marker),
                            )
                            .child(div().text_color(fg).child(line.text.clone()))
                    })
                    .collect()
            }),
        )
        .flex_1()
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::font_size()));

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .text_color(Theme::text())
            .child(header)
            .child(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(c: &CellComparison) -> Vec<(DiffKind, Option<usize>, Option<usize>, &str)> {
        c.lines
            .iter()
            .map(|l| (l.kind, l.left_number, l.right_number, l.text.as_str()))
            .collect()
    }

    #[test]
    fn json_pair_is_compared_pretty_printed_by_structure() {
        let c = compare_values(
            r#"{"b":2,"a":1,"c":{"x":true}}"#,
            r#"{"a":1,"b":3,"c":{"x":true}}"#,
        );
        assert_eq!(c.pretty, Some(StructuredDataKind::Json));
        // Keys sort, so reordering alone is no change; only `b` differs.
        let changed: Vec<_> = c
            .lines
            .iter()
            .filter(|l| l.kind != DiffKind::Same)
            .map(|l| (l.kind, l.text.trim()))
            .collect();
        assert_eq!(
            changed,
            vec![
                (DiffKind::Removed, r#""b": 2,"#),
                (DiffKind::Added, r#""b": 3,"#)
            ]
        );
        assert!(c.lines.len() > 4, "one line per member, not one long line");
        assert!(!c.identical());
    }

    #[test]
    fn xml_pair_is_pretty_printed() {
        let c = compare_values("<a><b>1</b><c>2</c></a>", "<a><b>1</b><c>3</c></a>");
        assert_eq!(c.pretty, Some(StructuredDataKind::Xml));
        assert!(c.lines.iter().any(|l| l.kind == DiffKind::Same));
        assert_eq!(
            c.lines
                .iter()
                .filter(|l| l.kind == DiffKind::Removed)
                .count(),
            1
        );
    }

    #[test]
    fn mixed_or_plain_values_are_compared_as_written() {
        let (left, right, pretty) = normalize_pair(r#"{"a":1}"#, "not json");
        assert_eq!(
            (left.as_str(), right.as_str(), pretty),
            (r#"{"a":1}"#, "not json", None)
        );
        let (left, right, pretty) = normalize_pair(r#"{"a":1}"#, "<a/>");
        assert_eq!(
            (left.as_str(), right.as_str(), pretty),
            (r#"{"a":1}"#, "<a/>", None)
        );
    }

    #[test]
    fn lines_carry_numbers_for_each_side() {
        let c = compare_values("one\ntwo\nthree", "one\n2\nthree\nfour");
        assert_eq!(c.pretty, None);
        assert_eq!(
            shape(&c),
            vec![
                (DiffKind::Same, Some(1), Some(1), "one"),
                (DiffKind::Removed, Some(2), None, "two"),
                (DiffKind::Added, None, Some(2), "2"),
                (DiffKind::Same, Some(3), Some(3), "three"),
                (DiffKind::Added, None, Some(4), "four"),
            ]
        );
    }

    #[test]
    fn equal_json_written_differently_is_identical() {
        let c = compare_values(r#"{"a":1,"b":[1,2]}"#, "{ \"b\": [1, 2], \"a\": 1 }");
        assert!(c.identical());
        assert!(!c.truncated);
    }
}
