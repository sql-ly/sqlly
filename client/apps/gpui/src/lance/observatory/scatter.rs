//! The PCA scatter plot: point selection, lasso, legend and painting.

use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui::TextAlign;

use crate::lance::view_support::shape_label;

use super::*;

fn scatter_theme_key() -> ScatterThemeKey {
    let palette = std::array::from_fn(Theme::categorical);
    (Theme::text_dim(), palette)
}

impl ObservatoryView {
    /// The points to paint, thinned to [`MAX_SCATTER_POINTS`] with selected
    /// points always kept. Memoized until points, selection, scale, or theme
    /// colors change so lasso drags do not rebuild on every mouse move.
    pub(super) fn scatter_points(&mut self) -> Arc<Vec<ScatterPoint>> {
        let theme_key = scatter_theme_key();
        if let Some(cache) = &self.scatter_points_cache
            && cache.theme_key == theme_key
        {
            return Arc::clone(&cache.points);
        }
        let (dim, palette) = theme_key;
        let has_selection = !self.selected_ids.is_empty();
        let selected: std::collections::HashSet<&str> =
            self.selected_ids.iter().map(String::as_str).collect();
        let points = Arc::new(
            scatter_paint_indices(self.points.len(), MAX_SCATTER_POINTS, |index| {
                selected.contains(self.points[index].id.as_str())
            })
            .into_iter()
            .map(|index| &self.points[index])
            .filter_map(|point| {
                let plane = self.scatter_scale.place(point.x, point.y)?;
                let color = point
                    .label
                    .as_ref()
                    .and_then(|label| self.color_indices.get(label))
                    .map(|index| palette[*index % palette.len()])
                    .unwrap_or(dim);
                Some(ScatterPoint {
                    plane,
                    color,
                    selected: !has_selection || selected.contains(point.id.as_str()),
                })
            })
            .collect(),
        );
        self.scatter_points_cache = Some(CachedScatterPoints {
            theme_key,
            points: Arc::clone(&points),
        });
        points
    }

    pub(super) fn legend(&self) -> (Vec<LegendEntry>, usize) {
        let Some(report) = &self.report else {
            return (Vec::new(), 0);
        };
        let mut entries: Vec<LegendEntry> = report
            .label_counts
            .iter()
            .filter(|(label, _)| label.as_str() != NULL_LABEL)
            .map(|(label, count)| LegendEntry {
                label: label.clone(),
                count: *count,
                color: self
                    .color_indices
                    .get(label)
                    .map(|index| Theme::categorical(*index))
                    .unwrap_or_else(Theme::text_dim),
            })
            .collect();
        let unlabeled = report.label_counts.get(NULL_LABEL).copied().unwrap_or(0);
        if unlabeled > 0 {
            entries.push(LegendEntry {
                label: crate::localization::text("lance.observatory.unlabeled").to_string(),
                count: unlabeled,
                color: Theme::text_dim(),
            });
        }
        let total = entries.len();
        entries.truncate(LEGEND_LIMIT);
        (entries, total.saturating_sub(LEGEND_LIMIT))
    }

    pub(super) fn on_scatter_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(layout) = self.scatter_layout.get() else {
            return;
        };
        if event.click_count >= 2 {
            self.clear_selection(cx);
            return;
        }
        self.lasso.begin(layout.plane(event.position));
        self.refresh_lasso_selection();
        self.rebuild_points_grid(cx);
        cx.notify();
    }

    pub(super) fn on_scatter_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !self.lasso.active {
            return;
        }
        if !event.dragging() {
            // The button was released outside the canvas; finish here.
            self.lasso.finish();
            self.rebuild_points_grid(cx);
            cx.notify();
            return;
        }
        let Some(layout) = self.scatter_layout.get() else {
            return;
        };
        self.lasso.extend(layout.plane(event.position));
        self.refresh_lasso_selection();
        cx.notify();
    }

    pub(super) fn on_scatter_up(&mut self, cx: &mut Context<Self>) {
        if self.lasso.active {
            self.lasso.finish();
            if !self.lasso.is_enclosing() {
                self.refresh_lasso_selection();
            }
            // The table follows the selection once the loop is drawn, not on
            // every drag step.
            self.rebuild_points_grid(cx);
            cx.notify();
        }
    }

    pub(super) fn refresh_lasso_selection(&mut self) {
        let selected = self.lasso.selection(&self.points, &self.scatter_scale);
        if self.selected_ids != selected {
            self.selected_ids = selected;
            self.scatter_points_cache = None;
        }
    }

    pub(super) fn render_scatter(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        body = body.child(self.render_projection_choice(cx));
        let Some(report) = self.report.clone() else {
            return body
                .child(empty_text("lance.observatory.no_report"))
                .into_any_element();
        };
        if let Some(element) = self.render_projection_outcome() {
            body = body.child(element);
        }
        let Some(pca) = report.pca.as_ref() else {
            return body
                .child(empty_text("lance.observatory.no_pca"))
                .into_any_element();
        };
        let (legend, more) = self.legend();
        let has_selection = !self.selected_ids.is_empty();
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(8.0)))
                .items_center()
                .child(section_label("lance.observatory.scatter_label"))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(format!(
                            "{} · {}",
                            crate::localization::format(
                                "lance.observatory.pca_variance",
                                &[
                                    (
                                        "first",
                                        &crate::localization::decimal(
                                            pca.explained_variance_ratio[0] * 100.0,
                                            1
                                        )
                                    ),
                                    (
                                        "second",
                                        &crate::localization::decimal(
                                            pca.explained_variance_ratio[1] * 100.0,
                                            1
                                        )
                                    ),
                                ],
                            ),
                            crate::localization::format(
                                "lance.observatory.sampled_points",
                                &[("count", &crate::localization::count(pca.sample_size))]
                            ),
                        )),
                ),
        );
        // The service's caveat is one fixed English sentence; word it from
        // the catalog so it follows the app language.
        if !pca.caveat.is_empty() {
            body = body.child(note_text("lance.observatory.pca_caveat"));
        }
        if let Some(key) = spread_note_key(ScatterSpread::of(&self.points)) {
            body = body.child(note_text(key));
        }
        if self.points.len() > MAX_SCATTER_POINTS {
            body = body.child(note(crate::localization::format(
                "lance.observatory.scatter_thinned",
                &[
                    ("shown", &MAX_SCATTER_POINTS.to_string()),
                    ("total", &crate::localization::count(self.points.len())),
                ],
            )));
        }
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(12.0)))
                .items_start()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Theme::scaled(4.0)))
                        .w(px(Theme::scaled(260.0)))
                        .child(section_label("lance.observatory.legend_label"))
                        .children(legend.iter().map(legend_row))
                        .when(legend.is_empty(), |element| {
                            element.child(note_text("lance.observatory.legend_no_labels"))
                        })
                        .when(more > 0, |element| {
                            element.child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.82)))
                                    .text_color(Theme::text_dim())
                                    .child(crate::localization::format(
                                        "lance.observatory.legend_more",
                                        &[("count", &crate::localization::count(more))],
                                    )),
                            )
                        }),
                )
                .child(
                    div()
                        .id("observatory-scatter")
                        .flex_1()
                        .min_w(px(Theme::scaled(280.0)))
                        .h(px(Theme::scaled(320.0)))
                        .relative()
                        .overflow_hidden()
                        .cursor(CursorStyle::Crosshair)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                this.on_scatter_down(event, cx)
                            }),
                        )
                        .child(self.scatter_element(cx)),
                ),
        );
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(8.0)))
                .items_center()
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(if has_selection {
                            crate::localization::format(
                                "lance.observatory.selection_summary",
                                &[(
                                    "count",
                                    &crate::localization::count(self.selected_ids.len()),
                                )],
                            )
                        } else {
                            crate::localization::text("lance.observatory.scatter_hint").to_string()
                        }),
                )
                .child(
                    Button::new("observatory-clear-selection")
                        .disabled_why(reason(
                            !has_selection,
                            "lance.disabled_reason.observatory_needs_selection",
                        ))
                        .label(crate::localization::text(
                            "lance.observatory.clear_selection_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_selection(cx))),
                )
                .child(
                    Button::new("observatory-show-point")
                        .disabled_why(
                            reason(
                                self.points_grid.is_none(),
                                "lance.disabled_reason.observatory_needs_points",
                            )
                            .or_else(|| {
                                reason(
                                    self.records_operation.is_active(),
                                    "lance.disabled_reason.busy",
                                )
                            }),
                        )
                        .label(crate::localization::text(
                            "lance.observatory.show_point_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.look_up_point(cx))),
                )
                .child(
                    Button::new("observatory-show-selection")
                        .disabled_why(
                            reason(
                                !has_selection,
                                "lance.disabled_reason.observatory_needs_selection",
                            )
                            .or_else(|| {
                                reason(
                                    self.records_operation.is_active(),
                                    "lance.disabled_reason.busy",
                                )
                            }),
                        )
                        .label(crate::localization::text(
                            "lance.observatory.show_selection_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.look_up_selection(cx))),
                ),
        );
        body.child(crate::lance::view_support::sized_grid_pane(
            "lance.observatory.points_label",
            self.points_grid.as_ref(),
            "lance.observatory.no_points",
            190.0,
            cx,
        ))
        .child(crate::lance::view_support::sized_grid_pane(
            "lance.observatory.selection_records_label",
            self.record_grid.as_ref(),
            "lance.observatory.no_selection_records",
            190.0,
            cx,
        ))
        .into_any_element()
    }

    /// The scatter plot plus the drag listeners that are only armed while a
    /// lasso is being drawn.
    pub(super) fn scatter_element(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let layout_cell = self.scatter_layout.clone();
        let points = self.scatter_points();
        let lasso = self.lasso.clone();
        let dragging = lasso.active;
        canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                layout_cell.set(Some(scatter_layout(bounds)));
                paint_scatter(bounds, &points, &lasso, window, cx);
                if dragging {
                    let moved = entity.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                        if phase == DispatchPhase::Bubble {
                            moved.update(cx, |this, cx| this.on_scatter_move(event, cx));
                        }
                    });
                    let released = entity;
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                        if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                            released.update(cx, |this, cx| this.on_scatter_up(cx));
                        }
                    });
                }
            },
        )
        .size_full()
    }
}

/// The note under the scatter heading when the points do not spread over
/// both axes, so a line or a single dot is not mistaken for a broken plot.
pub(super) fn spread_note_key(spread: ScatterSpread) -> Option<&'static str> {
    match spread {
        ScatterSpread::Plane => None,
        ScatterSpread::Line => Some("lance.observatory.scatter_flat_pc2"),
        ScatterSpread::Point => Some("lance.observatory.scatter_single_point"),
    }
}

pub(super) fn legend_row(entry: &LegendEntry) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(6.0)))
        .child(
            div()
                .size(px(Theme::scaled(10.0)))
                .rounded_full()
                .bg(entry.color),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .child(entry.label.clone()),
        )
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(crate::localization::count(entry.count)),
        )
        .into_any_element()
}

pub(super) fn scatter_layout(bounds: Bounds<Pixels>) -> ScatterLayout {
    let inset = Theme::scaled(10.0);
    // The PC1 axis label sits under the plot, inside the canvas.
    let label_band = axis_label_band(axis_font_size(), Theme::scaled_exact(1.0));
    ScatterLayout {
        origin_x: f32::from(bounds.origin.x) + inset,
        origin_y: f32::from(bounds.origin.y) + inset,
        width: (f32::from(bounds.size.width) - 2.0 * inset).max(1.0),
        height: (f32::from(bounds.size.height) - inset - label_band).max(1.0),
    }
}

fn axis_font_size() -> f32 {
    Theme::scaled_exact(11.0)
}

/// Room under the plot for the x-axis label: a gap, one text line, a gap.
pub(super) fn axis_label_band(font_size: f32, unit: f32) -> f32 {
    2.0 * unit + font_size * 1.3 + 4.0 * unit
}

pub(super) fn paint_scatter(
    bounds: Bounds<Pixels>,
    points: &[ScatterPoint],
    lasso: &Lasso,
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_quad(fill(bounds, Theme::panel_bg()));
    let layout = scatter_layout(bounds);
    for step in 1u8..4 {
        let x = layout.origin_x + layout.width * f32::from(step) / 4.0;
        paint_line(
            window,
            (x, layout.origin_y),
            (x, layout.origin_y + layout.height),
            Theme::border(),
            1.0,
        );
        let y = layout.origin_y + layout.height * f32::from(step) / 4.0;
        paint_line(
            window,
            (layout.origin_x, y),
            (layout.origin_x + layout.width, y),
            Theme::border(),
            1.0,
        );
    }
    window.paint_quad(outline(
        Bounds::new(
            point(px(layout.origin_x), px(layout.origin_y)),
            size(px(layout.width), px(layout.height)),
        ),
        Theme::border(),
        BorderStyle::Solid,
    ));
    // Selected points are solid discs with a text-colored ring; points
    // outside the lasso fade to a faint dot when a selection exists.
    let radius = Theme::scaled(4.0);
    for entry in points {
        let (x, y) = layout.window(entry.plane);
        let marker = Bounds::new(
            point(px(x - radius), px(y - radius)),
            size(px(radius * 2.0), px(radius * 2.0)),
        );
        let fill_color = if entry.selected {
            entry.color
        } else {
            entry.color.opacity(0.18)
        };
        let border_color = if entry.selected {
            Theme::text()
        } else {
            entry.color.opacity(0.5)
        };
        window.paint_quad(gpui::quad(
            marker,
            px(radius),
            fill_color,
            px(1.0),
            border_color,
            BorderStyle::Solid,
        ));
    }
    if lasso.vertices.len() >= 2 {
        let mut path = gpui::PathBuilder::stroke(px(Theme::scaled_exact(1.5)));
        let (x, y) = layout.window(lasso.vertices[0]);
        path.move_to(point(px(x), px(y)));
        for vertex in &lasso.vertices[1..] {
            let (x, y) = layout.window(*vertex);
            path.line_to(point(px(x), px(y)));
        }
        if lasso.is_enclosing() {
            path.close();
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, Theme::accent());
        }
    }
    let font_size = axis_font_size();
    // Right-aligned by its measured width, so a longer localized label is
    // not cut off at the canvas edge.
    let pc1 = shape_label(
        window,
        &crate::localization::text("lance.observatory.pc1"),
        font_size,
        Theme::text_dim(),
    );
    let _ = pc1.paint(
        point(
            px(layout.origin_x + layout.width - f32::from(pc1.width)),
            px(layout.origin_y + layout.height + Theme::scaled(2.0)),
        ),
        px(font_size * 1.3),
        TextAlign::Left,
        None,
        window,
        cx,
    );
    paint_label(
        window,
        cx,
        &crate::localization::text("lance.observatory.pc2"),
        (
            layout.origin_x + Theme::scaled(4.0),
            layout.origin_y + Theme::scaled(2.0),
        ),
        font_size,
        Theme::text_dim(),
    );
}

#[cfg(test)]
mod tests {
    use super::{ScatterSpread, axis_label_band, spread_note_key};

    #[test]
    fn only_a_degenerate_spread_gets_a_note() {
        assert_eq!(spread_note_key(ScatterSpread::Plane), None);
        for spread in [ScatterSpread::Line, ScatterSpread::Point] {
            let key = spread_note_key(spread).unwrap();
            assert!(
                !crate::localization::text(key).starts_with("lance."),
                "{key}"
            );
        }
    }

    #[test]
    fn the_axis_label_band_holds_a_whole_line() {
        for (font_size, unit) in [(11.0, 1.0), (13.75, 1.25), (22.0, 2.0)] {
            // The label is painted 2 units under the plot, one line tall.
            assert!(2.0 * unit + font_size * 1.3 < axis_label_band(font_size, unit));
        }
    }
}
