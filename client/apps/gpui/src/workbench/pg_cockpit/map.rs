//! A 2D map of sampled embeddings. A click picks a point, and its row can
//! start a search.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    BorderStyle, Bounds, Context, EventEmitter, Hsla, MouseButton, MouseDownEvent, Pixels, Point,
    Render, Window, div, point, px, size,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_services::pg_cockpit::map::{EmbeddingMap, embedding_map, unit_positions};
use sqlly_services::pg_cockpit::vectors::VectorColumn;

use super::super::kit::{self, CancelOnDrop, Load};
use super::search::label_choice;
use super::ui::{Choice, Hidden};
use super::{Target, ui};
use crate::localization;
use crate::theme::Theme;

/// Labels with a colour of their own; the rest share one.
const LEGEND: usize = 8;
const HIT_RADIUS: f32 = 12.0;

/// Search from the row with this key.
pub(super) struct SearchFrom(pub Vec<String>);

struct Drawn {
    map: EmbeddingMap,
    positions: Rc<Vec<(f32, f32)>>,
    /// Index into the legend, per point.
    groups: Rc<Vec<Option<usize>>>,
    legend: Vec<(String, usize)>,
}

pub(super) struct MapPane {
    target: Target,
    column: VectorColumn,
    hidden: Hidden,
    label: Choice,
    asking: bool,
    drawn: Load<Option<Drawn>>,
    picked: Option<usize>,
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    _work: Option<CancelOnDrop>,
}

impl EventEmitter<SearchFrom> for MapPane {}

/// The most common labels first, and the group of each point.
fn group(labels: &[Option<&str>]) -> (Vec<(String, usize)>, Vec<Option<usize>>) {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for label in labels.iter().flatten() {
        *counts.entry(label).or_default() += 1;
    }
    let mut legend: Vec<(&str, usize)> = counts.into_iter().collect();
    legend.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    legend.truncate(LEGEND);
    let groups = labels
        .iter()
        .map(|label| legend.iter().position(|(name, _)| Some(*name) == *label))
        .collect();
    let legend = legend
        .into_iter()
        .map(|(name, count)| (name.to_string(), count))
        .collect();
    (legend, groups)
}

fn place(bounds: Bounds<Pixels>, at: (f32, f32)) -> Point<Pixels> {
    point(
        bounds.origin.x + bounds.size.width * at.0,
        bounds.origin.y + bounds.size.height * at.1,
    )
}

fn nearest(bounds: Bounds<Pixels>, positions: &[(f32, f32)], at: Point<Pixels>) -> Option<usize> {
    let distance = |spot: (f32, f32)| {
        let spot = place(bounds, spot);
        f32::from(spot.x - at.x).hypot(f32::from(spot.y - at.y))
    };
    positions
        .iter()
        .enumerate()
        .map(|(i, spot)| (i, distance(*spot)))
        .filter(|(_, d)| *d <= HIT_RADIUS)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

impl MapPane {
    pub fn new(
        target: Target,
        column: VectorColumn,
        hidden: Hidden,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            label: label_choice(&column, &hidden, window, cx),
            target,
            column,
            hidden,
            asking: false,
            drawn: Load::Idle,
            picked: None,
            bounds: Rc::default(),
            _work: None,
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.column.size.sample_is_expensive() {
            self.asking = true;
        } else {
            self.run(cx);
        }
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        self.asking = false;
        self.picked = None;
        self.target.refresh();
        self.hidden.refresh(&self.target.profile);
        let label = self.label.name(cx);
        let (target, hidden) = (&self.column.target, &self.hidden);
        if hidden.hides(target, &self.column.column)
            || label.iter().any(|name| hidden.hides(target, name))
        {
            // Masked since this pane was made. The page replaces it.
            self.drawn = Load::Idle;
            return;
        }
        self.drawn = Load::Loading;
        let executor = self
            .target
            .ctx
            .services(&self.target.profile)
            .queries
            .clone();
        let (profile, column) = (self.target.profile.clone(), self.column.clone());
        let mask = kit::error_mask(&profile);
        let work = kit::run_signed(
            &self.target.ctx,
            [profile],
            cx,
            move |[profile], cancel| embedding_map(executor, profile, column, label, mask, cancel),
            |this: &mut Self, result, _| {
                this.drawn = match result {
                    Ok(map) => Load::Ready(map.map(|map| {
                        let labels: Vec<Option<&str>> = map
                            .projection
                            .points
                            .iter()
                            .map(|p| p.label.as_deref())
                            .collect();
                        let (legend, groups) = group(&labels);
                        Drawn {
                            positions: Rc::new(unit_positions(&map.projection)),
                            groups: Rc::new(groups),
                            legend,
                            map,
                        }
                    })),
                    Err(error) => Load::Error(error),
                };
            },
        );
        self._work = Some(work);
    }

    fn plot(&self, drawn: &Drawn, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let positions = drawn.positions.clone();
        let groups = drawn.groups.clone();
        let picked = self.picked;
        let bounds = self.bounds.clone();
        let palette: Vec<Hsla> = (0..LEGEND).map(Theme::categorical).collect();
        let (dim, outline) = (Theme::text_dim(), Theme::text());
        let side = px(Theme::scaled(440.0));
        div()
            .id("pg-cockpit-map")
            .w(side)
            .h(side)
            .border_1()
            .border_color(Theme::border())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    if let (Some(bounds), Load::Ready(Some(drawn))) =
                        (this.bounds.get(), &this.drawn)
                    {
                        this.picked = nearest(bounds, &drawn.positions, event.position);
                        cx.notify();
                    }
                }),
            )
            .child(
                gpui::canvas(
                    |_, _, _| (),
                    move |area, (), window, _| {
                        bounds.set(Some(area));
                        let mut dot = |i: usize, radius: f32, ring: Option<Hsla>| {
                            let at = place(area, positions[i]);
                            let color = groups[i]
                                .and_then(|group| palette.get(group))
                                .copied()
                                .unwrap_or(dim);
                            window.paint_quad(gpui::quad(
                                Bounds::new(
                                    point(at.x - px(radius), at.y - px(radius)),
                                    size(px(radius * 2.0), px(radius * 2.0)),
                                ),
                                px(radius),
                                color.opacity(0.75),
                                px(if ring.is_some() { 1.5 } else { 0.0 }),
                                ring.unwrap_or(color),
                                BorderStyle::Solid,
                            ));
                        };
                        for i in 0..positions.len() {
                            dot(i, 2.5, None);
                        }
                        if let Some(i) = picked {
                            dot(i, 6.0, Some(outline));
                        }
                    },
                )
                .size_full(),
            )
    }

    fn details(&self, drawn: &Drawn, cx: &mut Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let projection = &drawn.map.projection;
        let kept: f64 = projection.explained_variance_ratio.iter().sum();
        let side = ui::column()
            .max_w(px(s(320.0)))
            .child(ui::note(localization::format(
                "workbench.pg_cockpit.map.about",
                &[
                    ("points", localization::count(projection.points.len())),
                    ("percent", localization::decimal(kept * 100.0, 1)),
                ],
            )))
            .when(drawn.map.skipped > 0, |side| {
                side.child(ui::warning(localization::format(
                    "workbench.pg_cockpit.map.skipped",
                    &[("count", localization::count(drawn.map.skipped))],
                )))
            })
            .children(drawn.legend.iter().enumerate().map(|(i, (name, count))| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(
                        div()
                            .size(px(s(8.0)))
                            .flex_none()
                            .rounded_full()
                            .bg(Theme::categorical(i)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(name.replace(['\n', '\r'], " ")),
                    )
                    .child(ui::note(localization::count(*count)))
            }));
        let Some(i) = self.picked else {
            return side.child(ui::note(localization::text(
                "workbench.pg_cockpit.map.pick",
            )));
        };
        let target = &self.column.target;
        let Some(key) = drawn.map.keys.get(i).cloned() else {
            return side;
        };
        let shown = ui::key_names(&target.key)
            .into_iter()
            .zip(self.hidden.key_cells(target, &key))
            .map(|(name, value)| ui::code(format!("{name} = {value}")));
        let hidden = self.hidden.hides_key(target);
        side.children(shown)
            .children(
                projection
                    .points
                    .get(i)
                    .and_then(|p| p.label.as_ref())
                    .map(|label| div().child(label.replace(['\n', '\r'], " "))),
            )
            .child(
                Button::new("pg-cockpit-map-search")
                    .label(localization::text("workbench.pg_cockpit.map.search"))
                    .disabled(hidden)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SearchFrom(key.clone()));
                    })),
            )
    }
}

impl Render for MapPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = ui::column()
            .child(
                ui::row()
                    .child(ui::labeled(
                        localization::text("workbench.pg_cockpit.map.color_by"),
                        self.label.optional_view(ui::no_label()),
                    ))
                    .child(
                        Button::new("pg-cockpit-draw-map")
                            .primary()
                            .label(localization::text("workbench.pg_cockpit.map.draw"))
                            .disabled(self.drawn.is_loading())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start(cx);
                                cx.notify();
                            })),
                    ),
            )
            .children(self.asking.then(|| {
                ui::scan_question(
                    self.column.size,
                    1,
                    cx,
                    |this: &mut Self, _, cx| this.run(cx),
                    |this, _| this.asking = false,
                )
            }));
        match &self.drawn {
            Load::Idle => form.child(ui::note(localization::text(
                "workbench.pg_cockpit.map.intro",
            ))),
            Load::Loading => form.child(kit::loading()),
            Load::Error(error) => form.child(kit::error_block(error)),
            Load::Ready(None) => form.child(ui::note(localization::text(
                "workbench.pg_cockpit.map.too_few",
            ))),
            Load::Ready(Some(drawn)) => {
                let plot = self.plot(drawn, cx);
                let details = self.details(drawn, cx);
                form.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(Theme::scaled(14.0)))
                        .child(plot)
                        .child(details),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_labels_get_a_colour_and_missing_ones_do_not() {
        let mut labels = vec![Some("b"), Some("a"), Some("b"), None];
        let extra: Vec<String> = (0..LEGEND).map(|i| format!("x{i}")).collect();
        labels.extend(extra.iter().map(|name| Some(name.as_str())));
        let (legend, groups) = group(&labels);
        assert_eq!(legend[0], ("b".to_string(), 2));
        assert_eq!(legend.len(), LEGEND);
        assert_eq!(groups[..4], [Some(0), Some(1), Some(0), None]);
        assert_eq!(groups.last(), Some(&None), "past the legend");
    }

    #[test]
    fn a_click_finds_the_nearest_point_within_reach() {
        let bounds = Bounds::new(point(px(100.0), px(50.0)), size(px(200.0), px(200.0)));
        let positions = [(0.5, 0.5), (0.52, 0.5)];
        let at = |x: f32, y: f32| nearest(bounds, &positions, point(px(x), px(y)));
        assert_eq!(at(200.0, 150.0), Some(0));
        assert_eq!(at(204.5, 151.0), Some(1));
        assert_eq!(at(110.0, 60.0), None);
    }
}
