//! Shared frames for form controls: the label column, field wrapper, and
//! checkbox row the Settings window uses, lifted out so other dialogs render
//! their inputs at the same size, color, and alignment.
//!
//! The gpui-component widgets (`Input`, `Select`, `ColorPicker`, `Checkbox`)
//! theme their own chrome from the synced global theme. What they do NOT
//! carry is the text color of an `Input`'s value (inherited, and gpui's
//! default is black) or a consistent label column — that is what lives here.
//! Render the widgets at their default size (not `.small()`), as Settings
//! does, so every form in the app has the same control height.

use gpui::{AnyElement, IntoElement, ParentElement, Styled, div, px};

use crate::theme::Theme;

/// Minimum width of the label column in a [`labeled_row`].
pub const LABEL_MIN_W: f32 = 180.;
/// Gap between the label column and its control.
pub const LABEL_GAP: f32 = 12.;
/// Minimum width of a single field (text input, dropdown, value box).
pub const FIELD_MIN_W: f32 = 220.;

/// How far in a [`labeled_row`] keeps its control from the left edge at the
/// very least: the label column's minimum plus the gap. Content placed at this
/// inset (a lone checkbox) starts where the control zone opens.
pub fn control_column_inset() -> f32 {
    Theme::scaled(LABEL_MIN_W + LABEL_GAP)
}

/// A label on the left, its control ending at the row's right edge — the
/// Settings row. The label column takes the row's slack and wraps inside it
/// while the control keeps its own width, so every control in a pane ends on
/// one right edge however long its label or option text is. With a `min_w`
/// label and a left-anchored control, a long label shoved its control right
/// and every row left a dead column past its control.
pub fn labeled_row(label: impl IntoElement, control: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(LABEL_GAP)))
        .py(px(Theme::scaled(4.)))
        .child(
            div()
                .flex_1()
                .text_color(Theme::text())
                .text_size(px(Theme::font_size()))
                .min_w(px(Theme::scaled(LABEL_MIN_W)))
                .child(label),
        )
        .child(control)
        .into_any_element()
}

/// A label that takes the row's slack and a control ending at the row's
/// right edge: the checkbox row. A lone checkbox used to sit at the left
/// margin, the one control in a pane that did not end where the dropdowns
/// and inputs around it do. The label is grown here, whatever element the
/// caller passes, and the control keeps its own width.
pub fn trailing_row(label: impl IntoElement, control: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(LABEL_GAP)))
        .flex_1()
        // A flex item's automatic minimum is its min-content size, and a
        // text leaf reports its whole unwrapped line as min-content. Without
        // this the row refused to shrink below a long label and ran past its
        // column instead of wrapping the label.
        .min_w(px(0.))
        // The label is grown here on a content basis (rather than `flex_1`):
        // when the row itself is only as wide as its content, a zero flex
        // basis measures as zero and collapses the label. On a full-width row
        // it still takes all the slack, and shrinks to wrap when too long.
        .child(div().flex_auto().min_w(px(0.)).child(label))
        .child(div().flex_none().child(control))
        .into_any_element()
}

/// Wraps a text `Input` (or a `Select`) in the field frame: the minimum
/// width, and a pinned text color. `Input` paints its value with the
/// INHERITED text color (only the placeholder is themed internally), and
/// gpui's default text color is black, so a container that fails to provide
/// a themed color leaves dark-mode fields black-on-dark.
pub fn field(control: impl IntoElement) -> gpui::Div {
    div()
        .min_w(px(Theme::scaled(FIELD_MIN_W)))
        .text_color(Theme::text())
        .child(control)
}

/// Wraps a `Checkbox` so it sizes to its label. Left bare in a `flex_col`, the
/// container stretches edge-to-edge and the focus ring draws a box across the
/// whole form instead of around the control.
pub fn checkbox_row(checkbox: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .py(px(Theme::scaled(2.)))
        .text_color(Theme::text())
        .child(checkbox)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        Bounds, Context, InteractiveElement, Pixels, Render, TestAppContext, VisualTestContext,
        Window,
    };

    /// As wide as a Settings pane's content column in the default dialog.
    const COLUMN_W: f32 = 595.;
    const LONG_LABEL: &str = "Show the schema-qualified name of every column in the completion \
         list, including columns of tables reached through a foreign key";

    /// A column of rows at a fixed width, the way a Settings pane stacks them.
    struct Column {
        width: f32,
        rows: fn() -> Vec<AnyElement>,
    }

    impl Render for Column {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("column")
                .debug_selector(|| "column".to_string())
                .flex()
                .flex_col()
                .w(px(self.width))
                .text_size(px(Theme::font_size()))
                .children((self.rows)())
        }
    }

    /// A control of a known width that reports where it was laid out.
    fn control(selector: &'static str, width: f32) -> impl IntoElement {
        div()
            .id(selector)
            .debug_selector(move || selector.to_string())
            .w(px(width))
            .h(px(Theme::scaled(24.)))
    }

    /// Label text that reports the width of the label column it sits in.
    fn label(text: &'static str, selector: &'static str) -> impl IntoElement {
        div()
            .id(selector)
            .debug_selector(move || selector.to_string())
            .child(text)
    }

    fn open(
        cx: &mut TestAppContext,
        width: f32,
        rows: fn() -> Vec<AnyElement>,
    ) -> &mut VisualTestContext {
        let (_host, cx) = cx.add_window_view(|_window, _cx| Column { width, rows });
        cx.run_until_parked();
        cx
    }

    fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
        cx.debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is laid out"))
    }

    fn assert_on_rail(selector: &str, control: Bounds<Pixels>, column: Bounds<Pixels>) {
        let drift = f32::from(control.right()) - f32::from(column.right());
        assert!(
            drift.abs() <= 0.5,
            "{selector} must end on the column's right edge, it drifts {drift}px: \
             {control:?} vs {column:?}"
        );
    }

    /// The label column used to be a bare `min_w` with the control
    /// left-anchored right after it, so each row's control ended wherever its
    /// own label and width happened to stop. Every control now ends on one
    /// right edge, and a long label wraps instead of shoving its control
    /// right.
    #[gpui::test]
    fn labeled_row_ends_every_control_on_one_right_edge(cx: &mut TestAppContext) {
        let cx = open(cx, COLUMN_W, || {
            vec![
                labeled_row(
                    label("Keyword casing", "lbl-short"),
                    control("ctl-short", 220.),
                ),
                labeled_row(label(LONG_LABEL, "lbl-long"), control("ctl-long", 220.)),
                labeled_row("Tab width", control("ctl-stepper", 96.)),
                labeled_row(
                    "Indent",
                    field(
                        div()
                            .id("indent")
                            .debug_selector(|| "ctl-field".to_string())
                            .w_full()
                            .h(px(Theme::scaled(24.))),
                    ),
                ),
            ]
        });
        let column = bounds(cx, "column");
        let control_zone_opens_at = column.origin.x + px(Theme::scaled(LABEL_MIN_W + LABEL_GAP));
        for selector in ["ctl-short", "ctl-long", "ctl-stepper", "ctl-field"] {
            let control = bounds(cx, selector);
            assert_on_rail(selector, control, column);
            assert!(
                control.origin.x >= control_zone_opens_at - px(0.5),
                "{selector} must start past the label column: {control:?} vs {column:?}"
            );
        }

        // A long label wraps inside its column; it never moves its control.
        let (short_control, long_control) = (bounds(cx, "ctl-short"), bounds(cx, "ctl-long"));
        assert_eq!(
            (short_control.origin.x, short_control.size.width),
            (long_control.origin.x, long_control.size.width),
            "a long label must not shove its control to the right"
        );
        let (short, long) = (bounds(cx, "lbl-short"), bounds(cx, "lbl-long"));
        for text in [short, long] {
            assert_eq!(
                text.origin.x, column.origin.x,
                "labels start at the left edge: {text:?} vs {column:?}"
            );
        }
        assert!(
            long.size.height > short.size.height,
            "a long label wraps onto more lines: {long:?} vs {short:?}"
        );
        assert!(
            bounds(cx, "ctl-field").size.width >= px(Theme::scaled(FIELD_MIN_W)) - px(0.5),
            "a field keeps its minimum width"
        );
    }

    /// A lone checkbox used to hang at the left margin, the one control in a
    /// pane that did not end where the dropdowns around it do. Its box sits
    /// on the same right edge with its label at the left, in a full-width row
    /// and when the row is nested as another row's control.
    #[gpui::test]
    fn trailing_row_keeps_its_label_left_and_ends_on_one_right_edge(cx: &mut TestAppContext) {
        let cx = open(cx, COLUMN_W, || {
            vec![
                labeled_row("Sample", control("ctl-select", 220.)),
                checkbox_row(trailing_row(
                    label("Format as you go", "lbl-check"),
                    control("ctl-check", 16.),
                ))
                .into_any_element(),
                // Nested as another row's control, which makes the checkbox
                // row only as wide as its content.
                labeled_row(
                    "Auto-alias",
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(Theme::scaled(6.)))
                        .pl(px(Theme::scaled(24.)))
                        .child(checkbox_row(trailing_row(
                            label("Include schema", "lbl-sub"),
                            control("ctl-sub", 16.),
                        ))),
                ),
            ]
        });
        let column = bounds(cx, "column");
        let select = bounds(cx, "ctl-select");
        let (check, check_label) = (bounds(cx, "ctl-check"), bounds(cx, "lbl-check"));
        assert_on_rail("ctl-check", check, column);
        assert_eq!(
            check_label.origin.x, column.origin.x,
            "the label stays at the left edge: {check_label:?} vs {column:?}"
        );
        assert!(
            check.left() >= check_label.right(),
            "label and box never overlap: {check_label:?} vs {check:?}"
        );

        // Nested as another row's control, the row is only as wide as its
        // content: the label keeps its text width and the box still ends on
        // the rail like every other control.
        let (sub, sub_label) = (bounds(cx, "ctl-sub"), bounds(cx, "lbl-sub"));
        assert!(
            sub_label.size.width >= px(Theme::scaled(60.)),
            "a content-sized row keeps its label's text width: {sub_label:?}"
        );
        assert!(
            sub.left() >= sub_label.right(),
            "the label and box never overlap: {sub_label:?} vs {sub:?}"
        );
        assert_on_rail("ctl-sub", sub, column);
        assert!(
            sub_label.left() >= select.left(),
            "the nested row stays inside the control zone: {sub_label:?} vs {select:?}"
        );
    }

    /// A checkbox label too long for its row used to run straight past the
    /// box and out of the column: as a flex item the row's minimum size was
    /// the label's whole unwrapped line. The label now wraps and the box
    /// keeps its width and place.
    #[gpui::test]
    fn trailing_row_wraps_a_label_too_long_for_its_row(cx: &mut TestAppContext) {
        let width = Theme::scaled(240.);
        let cx = open(cx, width, || {
            vec![
                checkbox_row(trailing_row(
                    label("Format as you go", "lbl-short"),
                    control("ctl-short", 16.),
                ))
                .into_any_element(),
                checkbox_row(trailing_row(
                    label(LONG_LABEL, "lbl-long"),
                    control("ctl-long", 16.),
                ))
                .into_any_element(),
            ]
        });
        let column = bounds(cx, "column");
        let (short, long) = (bounds(cx, "lbl-short"), bounds(cx, "lbl-long"));
        let (short_box, long_box) = (bounds(cx, "ctl-short"), bounds(cx, "ctl-long"));
        assert_on_rail("ctl-long", long_box, column);
        assert!(
            (f32::from(long_box.size.width) - 16.).abs() <= 0.5,
            "the box keeps its width: {long_box:?}"
        );
        assert!(
            long.right() <= long_box.left(),
            "the label wraps instead of running under the box: {long:?} vs {long_box:?}"
        );
        assert!(
            long.size.height > short.size.height,
            "the long label wraps onto more lines: {long:?} vs {short:?}"
        );
        assert_eq!(
            long_box.origin.x, short_box.origin.x,
            "both boxes sit on the same edge"
        );
    }
}
