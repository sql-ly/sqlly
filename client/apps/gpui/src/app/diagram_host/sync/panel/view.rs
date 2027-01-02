//! How the panel is drawn.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement as _, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div, px, uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _};
use sqlly_diagram_introspection::design_diff::{ByHand, Decision, Side};
use sqlly_diagram_model::EntityId;

use super::words::{describe, heading};
use super::{Row, Section};
use crate::app::diagram_host::DiagramStudioHost;
use crate::chosen_button::ChosenButton as _;
use crate::localization::{format, text};

const PANEL_WIDTH: f32 = 440.0;
/// Two lines of text; the list only builds the rows on screen.
const ROW_HEIGHT: f32 = 44.0;

impl DiagramStudioHost {
    fn show_table(&mut self, id: EntityId, cx: &mut Context<Self>) {
        self.canvas
            .update(cx, |canvas, cx| canvas.focus_entity(id, cx));
    }

    pub(in crate::app::diagram_host) fn render_compare(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let panel = self.compare.as_ref()?;
        let (background, border, foreground, muted, warning) = {
            let theme = cx.theme();
            (
                theme.background,
                theme.border,
                theme.foreground,
                theme.muted_foreground,
                theme.warning,
            )
        };
        let rows = Arc::clone(&panel.rows);
        let list = uniform_list(
            "diagram-compare-rows",
            rows.len(),
            cx.processor(move |this: &mut Self, range: Range<usize>, _, cx| {
                range
                    .filter_map(|at| rows.get(at).copied())
                    .map(|row| this.render_compare_row(row, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .w_full()
        .flex_1();

        let conflicts = panel.comparison.count(Side::Conflict);
        let loses_data = panel
            .rows
            .iter()
            .any(|row| matches!(row, Row::Section(Section::LosesData, _)))
            || panel
                .keep_design()
                .iter()
                .any(|index| panel.comparison.changes[*index].drops_data());
        let database: Vec<usize> = panel
            .comparison
            .changes
            .iter()
            .enumerate()
            .filter(|(_, change)| change.side == Side::Database)
            .map(|(index, _)| index)
            .collect();
        let all_ticked = database.len() == panel.take.len();
        let undecided = panel.undecided();

        Some(
            div()
                .id("diagram-compare-panel")
                .w(px(PANEL_WIDTH))
                .flex_shrink_0()
                .h_full()
                .flex()
                .flex_col()
                .bg(background)
                .border_l_1()
                .border_color(border)
                .text_color(foreground)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(px(12.0))
                        .py(px(8.0))
                        .border_b_1()
                        .border_color(border)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(14.0))
                                        .child(text("workbench.schema_design.panel.title")),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.0))
                                        .text_color(muted)
                                        .child(SharedString::from(panel.binding.database.clone())),
                                ),
                        )
                        .child(
                            Button::new("diagram-compare-close")
                                .small()
                                .outline()
                                .label(text("workbench.schema_design.panel.close"))
                                .on_click(cx.listener(|this, _, _, cx| this.close_compare(cx))),
                        ),
                )
                .when(!panel.comparison.had_base, |body| {
                    body.child(
                        div()
                            .px(px(12.0))
                            .py(px(6.0))
                            .text_size(px(11.0))
                            .text_color(warning)
                            .child(text("workbench.schema_design.panel.no_record")),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .px(px(8.0))
                        .child(list),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .px(px(12.0))
                        .py(px(8.0))
                        .border_t_1()
                        .border_color(border)
                        .when(conflicts > 0, |footer| {
                            footer.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div().w_full().text_size(px(11.0)).text_color(muted).child(
                                            format(
                                                "workbench.schema_design.panel.undecided",
                                                &[("count", &undecided)],
                                            ),
                                        ),
                                    )
                                    .child(self.settle_all_button(
                                        "diagram-compare-keep-all",
                                        text("workbench.schema_design.panel.keep_all"),
                                        Decision::KeepDesign,
                                        cx,
                                    ))
                                    .child(self.settle_all_button(
                                        "diagram-compare-take-all",
                                        text("workbench.schema_design.panel.take_all"),
                                        Decision::TakeDatabase,
                                        cx,
                                    )),
                            )
                        })
                        .when(!database.is_empty(), |footer| {
                            footer.child(
                                Checkbox::new("diagram-compare-tick-all")
                                    .checked(all_ticked)
                                    .label(text("workbench.schema_design.panel.tick_all"))
                                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                        if let Some(panel) = this.compare.as_mut() {
                                            panel.take = if *checked {
                                                database.iter().copied().collect()
                                            } else {
                                                BTreeSet::new()
                                            };
                                            cx.notify();
                                        }
                                    })),
                            )
                        })
                        .when(loses_data, |footer| {
                            footer.child(
                                Checkbox::new("diagram-compare-destructive")
                                    .checked(panel.include_destructive)
                                    .label(text("workbench.schema_design.panel.include_lossy"))
                                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                        if let Some(panel) = this.compare.as_mut() {
                                            panel.include_destructive = *checked;
                                            cx.notify();
                                        }
                                    })),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .justify_end()
                                .gap(px(8.0))
                                .child(
                                    Button::new("diagram-compare-update")
                                        .small()
                                        .outline()
                                        .label(text("workbench.schema_design.panel.update"))
                                        .disabled(!panel.can_update())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.update_from_database(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("diagram-compare-script")
                                        .small()
                                        .primary()
                                        .label(text(if panel.writing {
                                            "workbench.schema_design.panel.script_busy"
                                        } else {
                                            "workbench.schema_design.panel.script"
                                        }))
                                        .disabled(!panel.can_script())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.request_migration(cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn settle_all_button(
        &self,
        id: &'static str,
        label: String,
        decision: Decision,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .xsmall()
            .outline()
            .label(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(panel) = this.compare.as_mut() {
                    panel.settled = panel
                        .conflicts()
                        .into_iter()
                        .map(|index| (index, decision))
                        .collect();
                    cx.notify();
                }
            }))
    }

    fn render_compare_row(&self, row: Row, cx: &mut Context<Self>) -> AnyElement {
        let frame = div()
            .h(px(ROW_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(4.0));
        let Some(panel) = self.compare.as_ref() else {
            return frame.into_any_element();
        };
        let muted = cx.theme().muted_foreground;
        let (index, change) = match row {
            Row::Section(section, count) => {
                let key = match section {
                    Section::Both => "workbench.schema_design.section.both",
                    Section::Database => "workbench.schema_design.section.database",
                    Section::Diagram => "workbench.schema_design.section.diagram",
                    Section::LosesData => "workbench.schema_design.section.loses_data",
                    Section::ByHand => "workbench.schema_design.section.by_hand",
                };
                let tint = match section {
                    Section::Both => cx.theme().warning,
                    Section::LosesData => cx.theme().danger,
                    _ => cx.theme().foreground,
                };
                let title = format(key, &[("count", &count)]);
                return frame
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tint)
                    .child(title)
                    .into_any_element();
            }
            Row::ByHand(at) => {
                let label = match panel.comparison.by_hand.get(at) {
                    Some(ByHand::SchemaMoved { table, from, to }) => format(
                        "workbench.schema_design.change.schema_moved",
                        &[("table", table), ("from", from), ("to", to)],
                    ),
                    Some(ByHand::Identity { table, column }) => format(
                        "workbench.schema_design.change.identity",
                        &[("table", table), ("column", column)],
                    ),
                    None => String::new(),
                };
                let tip = SharedString::from(label.clone());
                return frame
                    .id(("diagram-compare-by-hand", at))
                    .text_size(px(11.0))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .into_any_element();
            }
            Row::Change(index) => match panel.comparison.changes.get(index) {
                Some(change) => (index, change),
                None => return frame.into_any_element(),
            },
        };

        let design = self.session.read(cx).optimistic();
        let title = heading(change, design);
        let detail = describe(change);
        let on_canvas = change.table.filter(|id| design.entities.contains_key(id));
        let tip = SharedString::from(std::format!("{title}: {detail}"));
        let settled = panel.settled.get(&index).copied();
        let ticked = panel.take.contains(&index);
        let side = change.side;

        frame
            .id(("diagram-compare-change", index))
            .when(side == Side::Database, |row| {
                row.child(
                    Checkbox::new(("diagram-compare-take", index))
                        .checked(ticked)
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            if let Some(panel) = this.compare.as_mut() {
                                if *checked {
                                    panel.take.insert(index);
                                } else {
                                    panel.take.remove(&index);
                                }
                                cx.notify();
                            }
                        })),
                )
            })
            .child(
                div()
                    .id(("diagram-compare-text", index))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .when_some(on_canvas, |label, id| {
                        label
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.show_table(id, cx)))
                    })
                    .child(div().truncate().text_size(px(12.0)).child(title))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(muted)
                            .child(detail),
                    ),
            )
            .when(side == Side::Conflict, |row| {
                row.child(self.settle_button(
                    "diagram-compare-keep",
                    index,
                    text("workbench.schema_design.row.keep_diagram"),
                    Decision::KeepDesign,
                    settled,
                    cx,
                ))
                .child(self.settle_button(
                    "diagram-compare-use-database",
                    index,
                    text("workbench.schema_design.row.use_database"),
                    Decision::TakeDatabase,
                    settled,
                    cx,
                ))
            })
            .into_any_element()
    }

    fn settle_button(
        &self,
        id: &'static str,
        index: usize,
        label: String,
        decision: Decision,
        settled: Option<Decision>,
        cx: &mut Context<Self>,
    ) -> Button {
        let chosen = settled == Some(decision);
        Button::new((id, index))
            .xsmall()
            .label(label)
            .chosen(chosen)
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(panel) = this.compare.as_mut() {
                    // A second click takes the answer back.
                    if chosen {
                        panel.settled.remove(&index);
                    } else {
                        panel.settled.insert(index, decision);
                    }
                    cx.notify();
                }
            }))
    }
}
