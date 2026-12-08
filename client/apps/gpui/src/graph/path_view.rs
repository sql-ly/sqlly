//! Path view (feature 12): the selected path as a left-to-right chain of
//! node and edge cards, each with its label and properties, under the graph
//! canvas. The chain model (`PathChain`) is built in
//! `sqlly_intel::graph::view::path`; node colors come from `style.rs`.

use std::rc::Rc;

use gpui::{
    AnyElement, App, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_intel::graph::view::{GraphElement, LinkedSelection, PathChain, PathStep};

use crate::theme::Theme;

/// Properties shown per card before "+N more".
const MAX_PROPS: usize = 6;

pub type SelectHandler = Rc<dyn Fn(GraphElement, &mut Window, &mut App)>;
pub type StepHandler = Rc<dyn Fn(isize, &mut Window, &mut App)>;

/// Which chain to show: `index` wrapped into range (`None` when empty).
pub fn clamp_index(len: usize, index: usize) -> Option<usize> {
    (len > 0).then(|| index % len)
}

/// "+3 more" count for a card with `n` properties.
pub fn hidden_props(n: usize) -> usize {
    n.saturating_sub(MAX_PROPS)
}

fn prop_lines(props: &[(String, String)]) -> Vec<AnyElement> {
    let mut out: Vec<AnyElement> = props
        .iter()
        .take(MAX_PROPS)
        .map(|(k, v)| {
            div()
                .flex()
                .flex_row()
                .gap(px(4.0))
                .text_size(px(Theme::font_size_ratio(0.85)))
                .child(div().text_color(Theme::text_dim()).child(format!("{k}:")))
                .child(div().text_color(Theme::text()).child(truncate(v, 40)))
                .into_any_element()
        })
        .collect();
    let more = hidden_props(props.len());
    if more > 0 {
        out.push(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(crate::localization::format(
                    "graph.result_view.path.more_properties",
                    &[("count", more)],
                ))
                .into_any_element(),
        );
    }
    out
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max - 1).collect();
        s.push('…');
        s
    }
}

/// The strip: a header with prev/next and the chain of cards.
pub fn render_path_strip(
    chains: &[PathChain],
    index: usize,
    color_of: &dyn Fn(&str) -> Hsla,
    selection: &LinkedSelection,
    on_select: SelectHandler,
    on_step: StepHandler,
) -> AnyElement {
    let s = Theme::scaled;
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(s(6.0)))
        .px(px(s(8.0)))
        .h(px(Theme::bar_height(1.6)))
        .border_b_1()
        .border_color(Theme::border())
        .text_size(px(Theme::font_size_ratio(0.92)))
        .text_color(Theme::text_dim());
    let Some(i) = clamp_index(chains.len(), index) else {
        return div()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .child(header.child(crate::localization::text("graph.result_view.path.title")))
            .child(
                div()
                    .p(px(s(10.0)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("graph.result_view.path.none")),
            )
            .into_any_element();
    };
    let chain = &chains[i];
    let title = crate::localization::format(
        "graph.result_view.path.position",
        &[
            ("index", (i + 1).to_string()),
            ("count", chains.len().to_string()),
            ("hops", chain.hops().to_string()),
        ],
    );
    let prev = on_step.clone();
    let next = on_step;
    let header = header
        .child(div().flex_1().child(title))
        .when(chain.row != usize::MAX, |d| {
            d.child(crate::localization::format(
                "graph.result_view.path.row",
                &[("row", chain.row + 1)],
            ))
        })
        .child(
            Button::new("graph-path-prev")
                .label(crate::localization::text("graph.result_view.path.previous"))
                .ghost()
                .xsmall()
                .disabled(chains.len() < 2)
                .on_click(move |_, window, cx| prev(-1, window, cx)),
        )
        .child(
            Button::new("graph-path-next")
                .label(crate::localization::text("graph.result_view.path.next"))
                .ghost()
                .xsmall()
                .disabled(chains.len() < 2)
                .on_click(move |_, window, cx| next(1, window, cx)),
        );

    let mut row = div()
        .id("graph-path-chain")
        .flex()
        .flex_row()
        .items_start()
        .gap(px(s(4.0)))
        .p(px(s(8.0)))
        .overflow_x_scroll();
    for (k, step) in chain.steps.iter().enumerate() {
        let el = match step {
            PathStep::Node {
                id,
                label,
                caption,
                properties,
            } => {
                let selected = selection.has_node(id);
                let handler = on_select.clone();
                let target = GraphElement::Node(id.clone());
                div()
                    .id(SharedString::from(format!("graph-path-step-{k}")))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .min_w(px(s(96.0)))
                    .max_w(px(s(220.0)))
                    .p(px(s(6.0)))
                    .rounded(px(s(6.0)))
                    .border_1()
                    .border_color(if selected {
                        Theme::accent()
                    } else {
                        Theme::border()
                    })
                    .bg(Theme::bg())
                    .cursor_pointer()
                    .on_click(move |_, window, cx| handler(target.clone(), window, cx))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(s(5.0)))
                            .child(
                                div()
                                    .size(px(s(10.0)))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(color_of(id)),
                            )
                            .child(
                                div()
                                    .text_color(Theme::text())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(caption.clone()),
                            ),
                    )
                    .children(label.clone().map(|l| {
                        div()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(l)
                    }))
                    .children(prop_lines(properties))
                    .into_any_element()
            }
            PathStep::Edge {
                id,
                label,
                forward,
                properties,
            } => {
                let selected = selection.has_edge(id);
                let handler = on_select.clone();
                let target = GraphElement::Edge(id.clone());
                let text = label.clone().unwrap_or_default();
                let arrow = if *forward {
                    format!("── {text} ──▶")
                } else {
                    format!("◀── {text} ──")
                };
                div()
                    .id(SharedString::from(format!("graph-path-step-{k}")))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(2.0))
                    .pt(px(s(8.0)))
                    .px(px(s(4.0)))
                    .cursor_pointer()
                    .on_click(move |_, window, cx| handler(target.clone(), window, cx))
                    .child(
                        div()
                            .text_color(if selected {
                                Theme::accent()
                            } else {
                                Theme::text_dim()
                            })
                            .whitespace_nowrap()
                            .child(arrow),
                    )
                    .children(prop_lines(properties))
                    .into_any_element()
            }
        };
        row = row.child(el);
    }
    div()
        .flex()
        .flex_col()
        .border_t_1()
        .border_color(Theme::border())
        .bg(Theme::panel_bg())
        .child(header)
        .child(row)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_wraps_and_empty_has_none() {
        assert_eq!(clamp_index(0, 3), None);
        assert_eq!(clamp_index(3, 4), Some(1));
        assert_eq!(clamp_index(3, 2), Some(2));
    }

    #[test]
    fn long_property_lists_collapse() {
        assert_eq!(hidden_props(3), 0);
        assert_eq!(hidden_props(MAX_PROPS + 4), 4);
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
    }
}
