//! What a comparison with the database found, drawn over the cards.
//!
//! Marks are a picture of the moment the comparison ran. They sit on top of
//! the scene and never enter the document, and the legend says so and takes
//! them away again.

use std::collections::BTreeMap;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Bounds, Context, Hsla, InteractiveElement as _, IntoElement as _, ParentElement as _,
    Pixels, SharedString, Styled as _, TextAlign, TextRun, Window, div, point, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme, Sizable as _};
use sqlly_diagram_model::EntityId;
use sqlly_diagram_scene::DrawList;

use super::DiagramCanvas;
use super::paint::{at, quad};
use crate::panels::{fmt, text};

/// Names the legend spells out before it only counts.
const LISTED: usize = 8;

/// How a table or a column on the canvas differs from the database.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MarkKind {
    /// Only in the diagram.
    Added,
    /// On both sides, not the same.
    Changed,
}

/// The marks of one card.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EntityMark {
    /// The table itself; `None` when only its columns differ.
    pub kind: Option<MarkKind>,
    /// Columns by the name the card shows.
    pub columns: BTreeMap<String, MarkKind>,
}

/// Everything one comparison puts on the canvas.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CanvasMarks {
    /// Marks by card.
    pub entities: BTreeMap<EntityId, EntityMark>,
    /// Tables and `table.column`s only the database has: there is no card to
    /// mark, so the legend names them.
    pub only_in_database: Vec<String>,
}

impl CanvasMarks {
    /// True when there is nothing to show.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.only_in_database.is_empty()
    }

    /// How many cards are new, and how many are changed.
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        let added = self
            .entities
            .values()
            .filter(|mark| mark.kind == Some(MarkKind::Added))
            .count();
        (added, self.entities.len() - added)
    }
}

fn color(kind: MarkKind, cx: &App) -> Hsla {
    match kind {
        MarkKind::Added => cx.theme().success,
        MarkKind::Changed => cx.theme().warning,
    }
}

/// Paints `marks` over the cards of `list`. The sign in the corner says the
/// same as the color.
pub(super) fn paint_marks(
    marks: &CanvasMarks,
    list: &DrawList,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let (ox, oy) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
    for card in &list.cards {
        let Some(mark) = marks.entities.get(&card.entity) else {
            continue;
        };
        let kind = mark.kind.unwrap_or(MarkKind::Changed);
        let frame = at(card.frame, ox, oy);
        let line = color(kind, cx);
        window.paint_quad(quad(
            frame,
            gpui::transparent_black().into(),
            line,
            2.0,
            6.0,
        ));
        paint_sign(kind, frame, line, window, cx);
        for row in &card.rows {
            let Some(kind) = mark.columns.get(&row.name.content) else {
                continue;
            };
            let strip = at(row.rect, ox, oy);
            let line = color(*kind, cx);
            window.paint_quad(quad(
                strip,
                line.opacity(0.14).into(),
                gpui::transparent_black(),
                0.0,
                0.0,
            ));
            window.paint_quad(quad(
                Bounds {
                    origin: strip.origin,
                    size: size(px(3.0), strip.size.height),
                },
                line.into(),
                gpui::transparent_black(),
                0.0,
                0.0,
            ));
        }
    }
}

/// A small tab on the top edge of the card with `+` or `~`.
fn paint_sign(
    kind: MarkKind,
    frame: Bounds<Pixels>,
    line: Hsla,
    window: &mut Window,
    cx: &mut App,
) {
    let sign = match kind {
        MarkKind::Added => "+",
        MarkKind::Changed => "~",
    };
    let (font, text_color) = {
        let theme = cx.theme();
        (
            gpui::Font {
                family: theme.font_family.clone(),
                ..Default::default()
            },
            theme.background,
        )
    };
    let tab = Bounds {
        origin: point(
            frame.origin.x + frame.size.width - px(18.0),
            frame.origin.y - px(8.0),
        ),
        size: size(px(16.0), px(16.0)),
    };
    window.paint_quad(quad(tab, line.into(), gpui::transparent_black(), 0.0, 4.0));
    let shaped = window.text_system().shape_line(
        SharedString::from(sign),
        px(12.0),
        &[TextRun {
            len: sign.len(),
            color: text_color,
            font,
            background_color: None,
            underline: None,
            strikethrough: None,
        }],
        None,
    );
    let left = tab.origin.x + (tab.size.width - shaped.width) / 2.0;
    let _ = shaped.paint(
        point(left, tab.origin.y),
        px(16.0),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

impl DiagramCanvas {
    /// Shows what a comparison found, or nothing for `None`.
    pub fn set_marks(&mut self, marks: Option<CanvasMarks>, cx: &mut Context<Self>) {
        self.marks = marks.filter(|marks| !marks.is_empty()).map(Arc::new);
        cx.notify();
    }

    /// The marks on the canvas, if any.
    #[must_use]
    pub fn marks(&self) -> Option<&CanvasMarks> {
        self.marks.as_deref()
    }

    pub(super) fn render_marks_legend(
        &self,
        marks: &CanvasMarks,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (added, changed) = marks.counts();
        let missing = marks.only_in_database.len();
        let (background, border, foreground, muted, green, amber) = {
            let theme = cx.theme();
            (
                theme.background,
                theme.border,
                theme.foreground,
                theme.muted_foreground,
                theme.success,
                theme.warning,
            )
        };
        let entry = |sign: &'static str, tint: Hsla, label: String| {
            div()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .child(div().w(px(10.0)).text_color(tint).child(sign))
                .child(label)
        };
        let mut names = div().flex().flex_col().text_color(muted);
        for name in marks.only_in_database.iter().take(LISTED) {
            names = names.child(div().truncate().child(SharedString::from(name.clone())));
        }
        if missing > LISTED {
            names = names.child(fmt(
                "workbench.schema_design.legend.more",
                &[("count", &(missing - LISTED).to_string())],
            ));
        }
        div()
            .id("diagram-canvas-marks-legend")
            .absolute()
            .top(px(12.0))
            .left(px(12.0))
            .max_w(px(280.0))
            .occlude()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(background.opacity(0.94))
            .border_1()
            .border_color(border)
            .text_size(px(11.0))
            .text_color(foreground)
            .child(text("workbench.schema_design.legend.title"))
            .when(added > 0, |legend| {
                legend.child(entry(
                    "+",
                    green,
                    fmt(
                        "workbench.schema_design.legend.added",
                        &[("count", &added.to_string())],
                    ),
                ))
            })
            .when(changed > 0, |legend| {
                legend.child(entry(
                    "~",
                    amber,
                    fmt(
                        "workbench.schema_design.legend.changed",
                        &[("count", &changed.to_string())],
                    ),
                ))
            })
            .when(missing > 0, |legend| {
                legend
                    .child(entry(
                        "-",
                        muted,
                        fmt(
                            "workbench.schema_design.legend.only_in_database",
                            &[("count", &missing.to_string())],
                        ),
                    ))
                    .child(names)
            })
            .child(
                Button::new("diagram-canvas-marks-clear")
                    .xsmall()
                    .ghost()
                    .label(text("workbench.schema_design.legend.clear"))
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, _window, cx| {
                        this.set_marks(None, cx);
                    })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_whose_columns_differ_counts_as_changed() {
        let id = |n| EntityId::new(uuid::Uuid::from_u128(n));
        let mut marks = CanvasMarks::default();
        assert!(marks.is_empty());
        marks.entities.insert(
            id(1),
            EntityMark {
                kind: Some(MarkKind::Added),
                columns: BTreeMap::new(),
            },
        );
        marks.entities.insert(
            id(2),
            EntityMark {
                kind: None,
                columns: BTreeMap::from([("email".to_owned(), MarkKind::Added)]),
            },
        );
        assert_eq!(marks.counts(), (1, 1));
        assert!(!marks.is_empty());
    }
}
