//! One metric as a line over time. A time without a sample is a gap in the
//! line, never a zero.

use gpui::prelude::*;
use gpui::{Hsla, IntoElement, canvas, point, px};
use sqlly_kusto::metrics::Point;

use crate::theme::Theme;

/// Runs of neighbouring samples as fractions of the plot: across from the
/// left, and up from the bottom.
fn runs(points: &[Point], top: f64) -> Vec<Vec<(f32, f32)>> {
    let mut out = vec![Vec::new()];
    let last = points.len().saturating_sub(1).max(1) as f32;
    for (i, sample) in points.iter().enumerate() {
        match sample.value {
            Some(value) => {
                let up = if top > 0.0 { value / top } else { 0.0 };
                if let Some(run) = out.last_mut() {
                    run.push((i as f32 / last, up.clamp(0.0, 1.0) as f32));
                }
            }
            None => out.push(Vec::new()),
        }
    }
    out.retain(|run| !run.is_empty());
    out
}

/// `top` is the value at the upper edge; the lower edge is zero.
pub fn line(points: &[Point], top: f64, color: Hsla) -> impl IntoElement + use<> {
    let runs = runs(points, top);
    canvas(
        |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let (x, y) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
            let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            let at = |(across, up): (f32, f32)| point(px(x + w * across), px(y + h * (1.0 - up)));
            let mut base = gpui::PathBuilder::stroke(px(1.0));
            base.move_to(at((0.0, 0.0)));
            base.line_to(at((1.0, 0.0)));
            if let Ok(path) = base.build() {
                window.paint_path(path, Theme::border());
            }
            for run in &runs {
                let mut path = gpui::PathBuilder::stroke(px(1.5));
                let Some((first, rest)) = run.split_first() else {
                    continue;
                };
                path.move_to(at(*first));
                for sample in rest {
                    path.line_to(at(*sample));
                }
                if rest.is_empty() {
                    // A sample on its own still shows, as a short mark.
                    path.line_to(at(((first.0 + 0.01).min(1.0), first.1)));
                }
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            }
        },
    )
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_sample_breaks_the_line() {
        let points: Vec<Point> = [Some(0.0), Some(50.0), None, Some(200.0)]
            .into_iter()
            .map(|value| Point {
                at: chrono::DateTime::UNIX_EPOCH,
                value,
            })
            .collect();
        assert_eq!(
            runs(&points, 100.0),
            [vec![(0.0, 0.0), (1.0 / 3.0, 0.5)], vec![(1.0, 1.0)],]
        );
        assert!(runs(&[], 100.0).is_empty());
        assert_eq!(runs(&points[..1], 0.0), [vec![(0.0, 0.0)]]);
    }
}
