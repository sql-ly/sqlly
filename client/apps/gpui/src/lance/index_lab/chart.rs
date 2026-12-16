//! The recall/latency Pareto chart.

use super::*;

/// Recall (y, 0..1) against p50 latency (x, log scale). Pareto-optimal
/// configurations are filled markers joined by the frontier line; dominated
/// ones are hollow rings, so the distinction survives without color.
pub(super) fn paint_chart(
    bounds: Bounds<Pixels>,
    points: &[ChartPoint],
    window: &mut Window,
    cx: &mut App,
) {
    let scale = ChartScale::fit(points);
    let recall = RecallScale::fit(points);
    // Every configuration at the same recall: a recall axis would be an
    // empty band with every point on one edge, so latency is drawn alone
    // on one line and the title says which recall they share.
    let flat = RecallScale::uniform(points);
    window.paint_quad(fill(bounds, Theme::panel_bg()));
    window.paint_quad(outline(bounds, Theme::border(), BorderStyle::Solid));
    let origin_x = f32::from(bounds.origin.x);
    let origin_y = f32::from(bounds.origin.y);
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    let font_size = Theme::font_size_ratio(0.72);
    let insets = ChartInsets::for_font(font_size, Theme::scaled_exact(1.0));
    // No recall tick labels to leave room for on a flat chart.
    let left = origin_x
        + if flat.is_some() {
            insets.right
        } else {
            insets.left
        };
    let right = origin_x + width - insets.right;
    let top = origin_y + insets.top;
    let bottom = origin_y + height - insets.bottom;
    if right <= left || bottom <= top {
        return;
    }
    let plot = Bounds {
        origin: point(px(left), px(top)),
        size: size(px(right - left), px(bottom - top)),
    };
    window.paint_quad(gpui::quad(
        plot,
        px(0.0),
        Theme::bg(),
        px(1.0),
        Theme::border(),
        BorderStyle::Solid,
    ));
    // Latency runs from the first to the last x tick, both inset from the
    // frame by a marker's width, so a point at either end (the exact
    // configuration is often the slowest or fastest) stays inside the plot
    // instead of covering the recall tick labels left of it.
    let radius = Theme::scaled(5.0);
    let (data_left, data_right) = data_span(left, right, radius + Theme::scaled(3.0));
    // Recall gets the same inset, so a configuration at recall 1.00 (the
    // usual case) and its label sit below the frame instead of on it.
    let (data_top, data_bottom) = data_span(top, bottom, radius + Theme::scaled(3.0));
    let dim = Theme::text_dim();
    let flat_y = (data_top + data_bottom) / 2.0;
    if flat.is_some() {
        paint_line(
            window,
            (left, flat_y),
            (right, flat_y),
            Theme::border(),
            1.0,
        );
    }
    for step in 0..=4 {
        if flat.is_some() {
            break;
        }
        let t = step as f32 / 4.0;
        let y = data_bottom - t * (data_bottom - data_top);
        paint_line(window, (left, y), (right, y), Theme::border(), 1.0);
        // Three decimals once a tick step is under 0.05 (a zoomed axis).
        let value = recall.recall_at(t as f64);
        let label = if (recall.high - recall.low) / 4.0 < 0.05 {
            crate::localization::decimal(value, 3)
        } else {
            crate::localization::decimal(value, 2)
        };
        let line = shape_label(window, &label, font_size, dim);
        let label_x = left - f32::from(line.width) - Theme::scaled(4.0);
        let _ = line.paint(
            point(px(label_x), px(y - font_size * 0.65)),
            px(font_size * 1.3),
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
    for step in 0..=4 {
        let t = step as f32 / 4.0;
        let x = data_left + t * (data_right - data_left);
        paint_line(window, (x, top), (x, bottom), Theme::border(), 1.0);
        let label = format!(
            "{} ms",
            crate::localization::decimal(scale.latency_at(t as f64), 2)
        );
        let line = shape_label(window, &label, font_size, dim);
        let label_x = tick_label_x(
            x,
            f32::from(line.width),
            origin_x,
            origin_x + width,
            Theme::scaled(4.0),
        );
        let _ = line.paint(
            point(px(label_x), px(bottom + Theme::scaled(6.0))),
            px(font_size * 1.3),
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
    paint_label(
        window,
        cx,
        &if let Some(shared) = flat {
            crate::localization::format(
                "lance.index_lab.chart_flat_recall",
                &[(
                    "recall",
                    crate::localization::decimal(shared, super::grids::RECALL_DECIMALS),
                )],
            )
        } else if recall.is_full() {
            crate::localization::text("lance.index_lab.chart_y_axis")
        } else {
            crate::localization::format(
                "lance.index_lab.chart_y_axis_zoomed",
                &[
                    ("low", crate::localization::decimal(recall.low, 2)),
                    ("high", crate::localization::decimal(recall.high, 2)),
                ],
            )
        },
        (origin_x + Theme::scaled(4.0), origin_y + insets.title_top),
        font_size,
        dim,
    );
    let place = |point: &ChartPoint| -> Option<(f32, f32)> {
        let x = data_left + scale.x(point.latency_ms)? as f32 * (data_right - data_left);
        let y = if flat.is_some() {
            flat_y
        } else {
            data_bottom - recall.y(point.recall) as f32 * (data_bottom - data_top)
        };
        Some((x, y))
    };
    let mut frontier: Vec<(f32, f32)> = points
        .iter()
        .filter(|point| point.pareto)
        .filter_map(place)
        .collect();
    frontier.sort_by(|a, b| a.0.total_cmp(&b.0));
    if frontier.len() > 1 {
        let mut path = gpui::PathBuilder::stroke(px(Theme::scaled_exact(1.5)));
        path.move_to(point(px(frontier[0].0), px(frontier[0].1)));
        for vertex in &frontier[1..] {
            path.line_to(point(px(vertex.0), px(vertex.1)));
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, Theme::accent());
        }
    }
    // Label rectangles already painted: a label that would land on one is
    // left off (its point stays, and the grid below names every configuration).
    let mut labelled: Vec<LabelRect> = Vec::new();
    for entry in points {
        let Some((x, y)) = place(entry) else {
            continue;
        };
        let marker = Bounds {
            origin: point(px(x - radius), px(y - radius)),
            size: size(px(radius * 2.0), px(radius * 2.0)),
        };
        if entry.pareto {
            window.paint_quad(gpui::quad(
                marker,
                px(radius),
                Theme::accent(),
                px(0.0),
                gpui::transparent_black(),
                BorderStyle::Solid,
            ));
        } else {
            window.paint_quad(gpui::quad(
                marker,
                px(radius),
                Theme::panel_bg(),
                px(Theme::scaled(2.0)),
                Theme::text_dim(),
                BorderStyle::Solid,
            ));
        }
        let line = shape_label(
            window,
            &super::text::configuration_label(&entry.id),
            font_size,
            Theme::text(),
        );
        let label_width = f32::from(line.width);
        let label_x = if x + radius + Theme::scaled(4.0) + label_width > right {
            x - radius - Theme::scaled(4.0) - label_width
        } else {
            x + radius + Theme::scaled(4.0)
        };
        let rect = LabelRect {
            x: label_x,
            y: y - font_size * 0.65,
            width: label_width,
            height: font_size * 1.3,
        };
        if labelled.iter().any(|placed| placed.overlaps(&rect)) {
            continue;
        }
        labelled.push(rect);
        let _ = line.paint(
            point(px(label_x), px(y - font_size * 0.65)),
            px(font_size * 1.3),
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
}

/// Where a point's label was painted, in window pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LabelRect {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl LabelRect {
    fn overlaps(&self, other: &Self) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }
}

/// The x range points and ticks use: the plot inset by `pad` on both
/// sides, or the whole plot when it is too narrow for that.
fn data_span(left: f32, right: f32, pad: f32) -> (f32, f32) {
    if right - left > 4.0 * pad {
        (left + pad, right - pad)
    } else {
        (left, right)
    }
}

/// Centres an x tick label on its grid line but keeps it inside the chart
/// frame, so the last tick ("6.54 ms") doesn't spill past the right edge.
fn tick_label_x(x: f32, label_width: f32, frame_left: f32, frame_right: f32, margin: f32) -> f32 {
    (x - label_width / 2.0)
        .min(frame_right - margin - label_width)
        .max(frame_left)
}

#[cfg(test)]
mod tests {
    use super::{LabelRect, data_span, tick_label_x};

    #[test]
    fn crowded_point_labels_are_left_off_instead_of_overlapping() {
        let first = LabelRect {
            x: 100.0,
            y: 50.0,
            width: 120.0,
            height: 16.0,
        };
        let crowded = LabelRect {
            x: 110.0,
            y: 52.0,
            width: 120.0,
            height: 16.0,
        };
        let clear = LabelRect {
            x: 100.0,
            y: 80.0,
            width: 120.0,
            height: 16.0,
        };
        assert!(first.overlaps(&crowded));
        assert!(!first.overlaps(&clear));
    }

    #[test]
    fn end_points_sit_inside_the_plot() {
        assert_eq!(data_span(100.0, 500.0, 8.0), (108.0, 492.0));
        // Too narrow to inset: use the plot as is.
        assert_eq!(data_span(100.0, 120.0, 8.0), (100.0, 120.0));
    }

    #[test]
    fn tick_labels_stay_inside_the_frame() {
        // Middle labels stay centred on their line.
        assert_eq!(tick_label_x(200.0, 40.0, 0.0, 400.0, 4.0), 180.0);
        // The last label is pulled back inside the right edge.
        let last = tick_label_x(386.0, 40.0, 0.0, 400.0, 4.0);
        assert_eq!(last, 356.0);
        // A label wider than the frame still starts at the frame.
        assert_eq!(tick_label_x(10.0, 500.0, 0.0, 100.0, 4.0), 0.0);
    }
}
