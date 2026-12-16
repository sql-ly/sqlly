//! Latency (x, measured p50) against judged quality (y, nDCG@K, 0..1) for
//! every lane of every recorded run. Complete values are filled markers and
//! values that include unjudged hits are hollow rings, so the distinction
//! survives without color; the list beside the chart carries the same data.

use gpui::{BorderStyle, Bounds, Pixels, TextAlign, fill, outline, point, size};

use super::super::view_support::{paint_label, paint_line, shape_label};
use super::*;

pub(super) fn paint_tradeoff_chart(
    bounds: Bounds<Pixels>,
    points: &[TradeoffPoint],
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_quad(fill(bounds, Theme::panel_bg()));
    window.paint_quad(outline(bounds, Theme::border(), BorderStyle::Solid));
    let origin_x = f32::from(bounds.origin.x);
    let origin_y = f32::from(bounds.origin.y);
    let left = origin_x + Theme::scaled(48.0);
    let right = origin_x + f32::from(bounds.size.width) - Theme::scaled(14.0);
    let top = origin_y + Theme::scaled(18.0);
    let bottom = origin_y + f32::from(bounds.size.height) - Theme::scaled(30.0);
    if right <= left || bottom <= top || points.is_empty() {
        return;
    }
    let max_latency = points
        .iter()
        .map(|point| point.latency_ms)
        .fold(0.0_f64, f64::max)
        .max(f64::MIN_POSITIVE)
        * 1.1;
    let font_size = Theme::font_size_ratio(0.72);
    let dim = Theme::text_dim();
    for step in 0..=4 {
        let t = step as f32 / 4.0;
        let y = bottom - t * (bottom - top);
        paint_line(window, (left, y), (right, y), Theme::border(), 1.0);
        let label = format!("{t:.2}");
        let line = shape_label(window, &label, font_size, dim);
        let _ = line.paint(
            point(
                px(left - f32::from(line.width) - Theme::scaled(4.0)),
                px(y - font_size * 0.65),
            ),
            px(font_size * 1.3),
            TextAlign::Left,
            None,
            window,
            cx,
        );
        let x = left + t * (right - left);
        paint_line(window, (x, top), (x, bottom), Theme::border(), 1.0);
        let label = format!("{:.2} ms", max_latency * t as f64);
        let line = shape_label(window, &label, font_size, dim);
        let _ = line.paint(
            point(
                px(x - f32::from(line.width) / 2.0),
                px(bottom + Theme::scaled(6.0)),
            ),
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
        &crate::localization::text("lance.search_lab.chart_y_axis"),
        (origin_x + Theme::scaled(4.0), origin_y + Theme::scaled(2.0)),
        font_size,
        dim,
    );
    let radius = Theme::scaled(5.0);
    for entry in points {
        let x = left + (entry.latency_ms / max_latency).clamp(0.0, 1.0) as f32 * (right - left);
        let y = bottom - entry.quality.clamp(0.0, 1.0) as f32 * (bottom - top);
        let marker = Bounds {
            origin: point(px(x - radius), px(y - radius)),
            size: size(px(radius * 2.0), px(radius * 2.0)),
        };
        if entry.incomplete {
            window.paint_quad(gpui::quad(
                marker,
                px(radius),
                Theme::panel_bg(),
                px(Theme::scaled(2.0)),
                Theme::text_dim(),
                BorderStyle::Solid,
            ));
        } else {
            window.paint_quad(gpui::quad(
                marker,
                px(radius),
                Theme::accent(),
                px(0.0),
                gpui::transparent_black(),
                BorderStyle::Solid,
            ));
        }
        let line = shape_label(window, &entry.label, font_size, Theme::text());
        let width = f32::from(line.width);
        let label_x = if x + radius + Theme::scaled(4.0) + width > right {
            x - radius - Theme::scaled(4.0) - width
        } else {
            x + radius + Theme::scaled(4.0)
        };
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
