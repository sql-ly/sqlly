//! The Extent X-ray bar chart: one focusable, clickable row per bar with
//! a text summary of the fullest one.

use super::*;

pub(super) fn chart_card(
    title: String,
    bars: Vec<(BarSelection, usize)>,
    d: &Distribution,
    selected: Option<BarSelection>,
    focus: &[(BarSelection, FocusHandle)],
    id_prefix: &'static str,
    cx: &mut Context<ExtentXrayView>,
) -> Div {
    let s = Theme::scaled;
    let max = d.max().max(1);
    let total = d.total().max(1);
    // Text alternative: the fullest bar, in words.
    let summary = bars
        .iter()
        .max_by_key(|(_, count)| *count)
        .filter(|(_, count)| *count > 0)
        .map(|(bar, count)| {
            localization::format(
                "extent_xray.chart.summary_line",
                &[
                    ("bar_label", bar_label(*bar)),
                    ("count", group_digits(*count as u64)),
                    ("share", format_pct(*count as f64 * 100.0 / total as f64)),
                ],
            )
        });
    let rows = bars.into_iter().enumerate().map(|(i, (bar, count))| {
        let is_selected = selected == Some(bar);
        let fill = if is_selected {
            Theme::accent()
        } else {
            Theme::text_dim()
        };
        let handle = focus.iter().find(|(b, _)| *b == bar).map(|(_, h)| h);
        div()
            .id(SharedString::from(format!("{id_prefix}-{i}")))
            .when_some(handle, |d, h| d.track_focus(h))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .h(px(Theme::row_height()))
            .px(px(s(4.0)))
            .rounded(px(s(3.0)))
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|d| d.border_color(Theme::accent()))
            .cursor_pointer()
            .when(is_selected, |d| d.bg(Theme::selection_fill()))
            .hover(|d| d.bg(Theme::row_hover()))
            .on_click(cx.listener(move |this, _, _, cx| this.select_bar(bar, cx)))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                let k = &event.keystroke;
                if !k.modifiers.modified() && matches!(k.key.as_str(), "enter" | "space") {
                    this.select_bar(bar, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .w(px(s(120.0)))
                    .flex_none()
                    .truncate()
                    .text_color(Theme::text_dim())
                    .child(bar_label(bar)),
            )
            .child(
                div().flex_1().h(px(s(10.0))).child(
                    div()
                        .h_full()
                        .w(relative(count as f32 / max as f32))
                        .min_w(px(if count > 0 { 2.0 } else { 0.0 }))
                        .rounded(px(s(2.0)))
                        .bg(fill),
                ),
            )
            .child(
                div()
                    .w(px(s(52.0)))
                    .flex_none()
                    .text_right()
                    .font_family(Theme::editor_font_family())
                    .child(group_digits(count as u64)),
            )
    });
    // No card box: a section title and space, like the health checks. The
    // "Most extents" line sits under the title, not after the bars: the two
    // charts have different row counts, so a trailing caption landed at a
    // different height in each and the longer one was cut by the grid pane.
    let caption = |text: String| {
        div()
            .text_size(px(Theme::font_size_ratio(0.85)))
            .text_color(Theme::text_dim())
            .child(text)
    };
    let mut card = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .child(section_title(title))
        .children(summary.map(caption))
        .child(caption(localization::text("extent_xray.chart.filter_hint")).pb(px(s(4.0))))
        .children(rows);
    if d.unknown > 0 {
        card = card.child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(localization::format(
                    "extent_xray.chart.unknown_note",
                    &[("count", group_digits(d.unknown as u64))],
                )),
        );
    }
    card
}
