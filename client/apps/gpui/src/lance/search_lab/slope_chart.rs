//! Ranking movement as a slope chart: each hit is a line from its baseline
//! rank (left axis) to its candidate rank (right axis). A hit only one lane
//! returned starts or ends on a "not in list" row below the deepest rank,
//! so it never shares a row (and a label) with the other lane's hit at the
//! same rank. Direction is carried by the line's slope, the ▲/▼ mark beside
//! the candidate label and a dashed line for downward moves; colour only
//! reinforces it, and the two trend colours differ in lightness too.

use gpui::{BorderStyle, Bounds, Pixels, TextAlign, fill, outline, point};

use super::super::view_support::{paint_line, shape_label};
use super::search_lab_model::RankMovementRow;
use super::*;

/// One hit's movement: `None` on a side means that lane did not return it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SlopeLine {
    pub record: String,
    pub from: Option<usize>,
    pub to: Option<usize>,
}

impl SlopeLine {
    /// Improved (moved up or newly added), worse (moved down or dropped),
    /// or unchanged.
    pub fn trend(&self) -> std::cmp::Ordering {
        match (self.from, self.to) {
            (Some(from), Some(to)) => to.cmp(&from).reverse(),
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, None) => std::cmp::Ordering::Equal,
        }
    }
}

/// The mark painted after a hit's candidate-side label: ▲ and the steps it
/// climbed, ▼ and the steps it fell, a bare ▲ for a hit only the candidate
/// returned. `None` for an unchanged hit, or one the candidate dropped
/// (it has no candidate-side label; its dashed line ends on "not in list").
pub(super) fn movement_mark(line: &SlopeLine) -> Option<String> {
    match (line.from, line.to) {
        (Some(from), Some(to)) if to < from => Some(format!("▲{}", from - to)),
        (Some(from), Some(to)) if to > from => Some(format!("▼{}", to - from)),
        (None, Some(_)) => Some("▲".to_owned()),
        _ => None,
    }
}

/// Whether a line is drawn dashed: every downward move and every dropped
/// hit, so up and down differ in line style as well as colour.
pub(super) fn dashed(line: &SlopeLine) -> bool {
    line.trend() == std::cmp::Ordering::Less
}

/// How far apart, in OKLab lightness, the "moved up" and "moved down"
/// colours must sit. Measured perceptually (not in HSL, where a saturated
/// green and amber at the same HSL lightness already differ), and wide
/// enough that the two still read apart once a thin line anti-aliases.
pub(super) const MIN_TREND_LIGHTNESS_GAP: f32 = 0.22;

/// The contrast a trend colour keeps on the chart's background while the
/// up colour eases toward it: lines and legend text stay above 3:1.
const MIN_TREND_CONTRAST: f32 = 3.2;

/// The lightest and darkest OKLab lightness a trend colour is moved to.
const TREND_LIGHTNESS_RANGE: (f32, f32) = (0.30, 0.94);

/// Ranking lines are drawn this wide, so their colour survives
/// anti-aliasing.
pub(super) const TREND_LINE_WIDTH: f32 = 2.0;

/// `color` with its HSL lightness moved until its OKLab lightness is
/// `target` (hue and saturation kept).
fn with_perceived_lightness(color: gpui::Hsla, target: f32) -> gpui::Hsla {
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..30 {
        let mid = (low + high) / 2.0;
        let probe = gpui::Hsla { l: mid, ..color };
        if crate::theme::oklab(probe)[0] < target {
            low = mid;
        } else {
            high = mid;
        }
    }
    gpui::Hsla {
        l: (low + high) / 2.0,
        ..color
    }
}

/// The "moved up" and "moved down" colours for a theme's success and
/// warning colours on `background`: at least `MIN_TREND_LIGHTNESS_GAP`
/// apart in OKLab lightness, with down on the far side from the background
/// (lighter on a dark page, darker on a light one). The up colour eases
/// toward the background first, as far as it can while keeping
/// `MIN_TREND_CONTRAST` there, so the down colour moves as little as
/// possible and keeps reading as a warning: pushing it all the way made
/// Graphite Dark's dashed down lines near white, louder than the green up
/// lines and no longer amber. Down moves for whatever is left, then up
/// again if down runs out of room.
pub(super) fn trend_colors_for(
    up: gpui::Hsla,
    down: gpui::Hsla,
    background: gpui::Hsla,
) -> (gpui::Hsla, gpui::Hsla) {
    let lightness = |color| crate::theme::oklab(color)[0];
    let (up_l, down_l) = (lightness(up), lightness(down));
    let (darkest, lightest) = TREND_LIGHTNESS_RANGE;
    // +1: down sits above up (dark page); -1: below it (light page).
    let sign = if lightness(background) < 0.5 {
        1.0
    } else {
        -1.0
    };
    let missing = MIN_TREND_LIGHTNESS_GAP - sign * (down_l - up_l);
    if missing <= 0.0 {
        return (up, down);
    }
    let wanted = up_l - sign * missing;
    let up_target = (0..=20)
        .map(|step| wanted + (up_l - wanted) * step as f32 / 20.0)
        .find(|l| {
            let eased = with_perceived_lightness(up, *l);
            crate::theme::contrast_ratio(eased, background) >= MIN_TREND_CONTRAST
        })
        .unwrap_or(up_l);
    let eased_up = if up_target == up_l {
        up
    } else {
        with_perceived_lightness(up, up_target)
    };
    let still_missing = MIN_TREND_LIGHTNESS_GAP - sign * (down_l - up_target);
    if still_missing <= 0.0 {
        return (eased_up, down);
    }
    let down_target = (down_l + sign * still_missing).clamp(darkest, lightest);
    let down = with_perceived_lightness(down, down_target);
    let rest = MIN_TREND_LIGHTNESS_GAP - sign * (down_target - up_target);
    if rest <= 0.0 {
        return (eased_up, down);
    }
    (with_perceived_lightness(up, up_target - sign * rest), down)
}

/// The "moved up" and "moved down" colours for the current theme.
pub(super) fn trend_colors() -> (gpui::Hsla, gpui::Hsla) {
    trend_colors_for(Theme::success(), Theme::warning(), Theme::bg())
}

/// The contrast the legend's words keep: they are text, so 4.5:1, where
/// the lines only need 3:1.
const LEGEND_TEXT_CONTRAST: f32 = 4.5;

/// `color` as legend text on `background`: unchanged when it already
/// reads at [`LEGEND_TEXT_CONTRAST`], otherwise moved away from the
/// background (darker on a light page, lighter on a dark one) just far
/// enough. The sixth critique measured Light's "moved up" key at 4.41:1.
pub(super) fn legend_text_color(color: gpui::Hsla, background: gpui::Hsla) -> gpui::Hsla {
    let clears = |c| crate::theme::contrast_ratio(c, background) >= LEGEND_TEXT_CONTRAST + 0.02;
    if clears(color) {
        return color;
    }
    let start = crate::theme::oklab(color)[0];
    let sign = if crate::theme::oklab(background)[0] < 0.5 {
        1.0
    } else {
        -1.0
    };
    (1..=40)
        .map(|step| {
            with_perceived_lightness(color, (start + sign * step as f32 * 0.01).clamp(0.0, 1.0))
        })
        .find(|c| clears(*c))
        .unwrap_or(color)
}

fn paint_dashed_line(
    window: &mut Window,
    from: (f32, f32),
    to: (f32, f32),
    color: gpui::Hsla,
    width: f32,
) {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length = (dx * dx + dy * dy).sqrt();
    let dash = Theme::scaled(5.0);
    let gap = Theme::scaled(4.0);
    if length <= dash {
        paint_line(window, from, to, color, width);
        return;
    }
    let mut at = 0.0;
    while at < length {
        let end = (at + dash).min(length);
        let point_at = |t: f32| (from.0 + dx * t / length, from.1 + dy * t / length);
        paint_line(window, point_at(at), point_at(end), color, width);
        at = end + gap;
    }
}

/// The lines to draw and the deepest rank either lane returned.
pub(super) fn slope_lines(rows: &[RankMovementRow]) -> (Vec<SlopeLine>, usize) {
    let lines: Vec<SlopeLine> = rows
        .iter()
        .filter(|row| row.baseline_rank.is_some() || row.candidate_rank.is_some())
        .map(|row| SlopeLine {
            record: row.record_id.clone(),
            from: row.baseline_rank,
            to: row.candidate_rank,
        })
        .collect();
    let deepest = lines
        .iter()
        .flat_map(|line| [line.from, line.to])
        .flatten()
        .max()
        .unwrap_or(0);
    (lines, deepest)
}

/// Points per rank step, and the chart height for `deepest` ranks, plus
/// the "not in list" row when some hit is missing from one lane.
pub(super) const RANK_STEP: f32 = 18.0;

pub(super) fn chart_height(lines: &[SlopeLine], deepest: usize) -> f32 {
    let rows = deepest.max(1) + if has_unlisted(lines) { 2 } else { 0 };
    Theme::scaled(RANK_STEP) * rows as f32 + Theme::scaled(52.0)
}

fn has_unlisted(lines: &[SlopeLine]) -> bool {
    lines
        .iter()
        .any(|line| line.from.is_none() || line.to.is_none())
}

/// The chart row of a line's left and right end: its rank on that side, or
/// the "not in list" row (one blank row below the deepest rank) when that
/// lane did not return the hit.
fn end_rows(line: &SlopeLine, deepest: usize) -> (usize, usize) {
    let unlisted = deepest + 2;
    (line.from.unwrap_or(unlisted), line.to.unwrap_or(unlisted))
}

pub(super) fn paint_slope_chart(
    bounds: Bounds<Pixels>,
    lines: &[SlopeLine],
    deepest: usize,
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_quad(fill(bounds, Theme::bg()));
    window.paint_quad(outline(bounds, Theme::border(), BorderStyle::Solid));
    if lines.is_empty() || deepest == 0 {
        return;
    }
    let origin_x = f32::from(bounds.origin.x);
    let origin_y = f32::from(bounds.origin.y);
    let width = f32::from(bounds.size.width);
    let font_size = Theme::font_size_ratio(0.72);
    let dim = Theme::text_dim();
    // Margins hold the record labels and the "not in list" ends.
    let margin = (width * 0.22).clamp(Theme::scaled(90.0), Theme::scaled(220.0));
    let left = origin_x + margin;
    let right = origin_x + width - margin;
    let top = origin_y + Theme::scaled(30.0);
    let step = Theme::scaled(RANK_STEP);
    if right <= left {
        return;
    }
    let y = |rank: usize| top + (rank.saturating_sub(1)) as f32 * step;
    let label = |window: &mut Window,
                 cx: &mut App,
                 text: &str,
                 x: f32,
                 y: f32,
                 align: TextAlign,
                 color: gpui::Hsla| {
        let line = shape_label(window, text, font_size, color);
        let x = match align {
            TextAlign::Right => x - f32::from(line.width),
            TextAlign::Center => x - f32::from(line.width) / 2.0,
            TextAlign::Left => x,
        };
        let _ = line.paint(
            point(px(x), px(y - font_size * 0.65)),
            px(font_size * 1.3),
            TextAlign::Left,
            None,
            window,
            cx,
        );
    };
    let header_y = origin_y + Theme::scaled(12.0);
    label(
        window,
        cx,
        &crate::localization::text("lance.search_lab.slope_baseline"),
        left,
        header_y,
        TextAlign::Center,
        dim,
    );
    label(
        window,
        cx,
        &crate::localization::text("lance.search_lab.slope_candidate"),
        right,
        header_y,
        TextAlign::Center,
        dim,
    );
    // The two rank axes.
    let bottom = y(deepest);
    paint_line(window, (left, top), (left, bottom), Theme::border(), 1.0);
    paint_line(window, (right, top), (right, bottom), Theme::border(), 1.0);
    let not_listed = crate::lance::view_support::not_in_list_text();
    let (up_color, down_color) = trend_colors();
    for line in lines {
        let color = match line.trend() {
            std::cmp::Ordering::Greater => up_color,
            std::cmp::Ordering::Less => down_color,
            std::cmp::Ordering::Equal => dim,
        };
        if line.from.is_none() && line.to.is_none() {
            continue;
        }
        let (from_row, to_row) = end_rows(line, deepest);
        let (start, end) = ((left, y(from_row)), (right, y(to_row)));
        if dashed(line) {
            paint_dashed_line(window, start, end, color, TREND_LINE_WIDTH);
        } else {
            paint_line(window, start, end, color, TREND_LINE_WIDTH);
        }
        for (x, rank) in [(left, line.from), (right, line.to)] {
            if let Some(rank) = rank {
                // Rank numbers sit just inside their axis.
                let (x, align) = if x == left {
                    (x - Theme::scaled(4.0), TextAlign::Right)
                } else {
                    (x + Theme::scaled(4.0), TextAlign::Left)
                };
                label(window, cx, &rank.to_string(), x, y(rank), align, dim);
            }
        }
        // Record names on each side the hit is listed on.
        if let Some(from) = line.from {
            label(
                window,
                cx,
                &line.record,
                left - Theme::scaled(24.0),
                y(from),
                TextAlign::Right,
                Theme::text(),
            );
        }
        if let Some(to) = line.to {
            let text = match movement_mark(line) {
                Some(mark) => format!("{} {mark}", line.record),
                None => line.record.clone(),
            };
            label(
                window,
                cx,
                &text,
                right + Theme::scaled(24.0),
                y(to),
                TextAlign::Left,
                Theme::text(),
            );
        }
    }
    // One "not in list" label per side, on the row the one-lane hits
    // start or end on.
    let unlisted = y(deepest + 2);
    if lines.iter().any(|line| line.from.is_none()) {
        label(
            window,
            cx,
            &not_listed,
            left - Theme::scaled(24.0),
            unlisted,
            TextAlign::Right,
            dim,
        );
    }
    if lines.iter().any(|line| line.to.is_none()) {
        label(
            window,
            cx,
            &not_listed,
            right + Theme::scaled(24.0),
            unlisted,
            TextAlign::Left,
            dim,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_retrieval::{RankChange, TieSensitivity};

    fn row(id: &str, from: Option<usize>, to: Option<usize>) -> RankMovementRow {
        RankMovementRow {
            record_id: id.into(),
            baseline_rank: from,
            candidate_rank: to,
            rank_delta: None,
            change: RankChange::Moved,
            membership: super::super::search_lab_model::HitMembership::Overlap,
            relevance: None,
            tie_sensitivity: TieSensitivity::NotSensitive,
        }
    }

    #[test]
    fn lines_carry_both_ranks_and_the_deepest_rank_sizes_the_chart() {
        let (lines, deepest) = slope_lines(&[
            row("a", Some(1), Some(2)),
            row("b", Some(2), Some(1)),
            row("c", Some(3), None),
            row("d", None, Some(5)),
        ]);
        assert_eq!(lines.len(), 4);
        assert_eq!(deepest, 5);
        assert_eq!(lines[0].trend(), std::cmp::Ordering::Less, "a moved down");
        assert_eq!(lines[1].trend(), std::cmp::Ordering::Greater, "b moved up");
        assert_eq!(lines[2].trend(), std::cmp::Ordering::Less, "c was dropped");
        assert_eq!(lines[3].trend(), std::cmp::Ordering::Greater, "d was added");
        assert!(chart_height(&lines[..2], 10) > chart_height(&lines[..2], 2));
        assert!(chart_height(&lines, 5) > chart_height(&lines[..2], 5));
    }

    #[test]
    fn a_hit_missing_from_one_lane_ends_below_every_rank() {
        let (lines, deepest) = slope_lines(&[
            row("kept", Some(7), Some(7)),
            row("dropped", Some(6), None),
            row("added", None, Some(6)),
        ]);
        let ranked = |row: usize| row <= deepest;
        let (from, to) = end_rows(&lines[0], deepest);
        assert!(ranked(from) && ranked(to));
        let (from, to) = end_rows(&lines[1], deepest);
        assert!(
            ranked(from) && !ranked(to),
            "dropped ends on the not-in-list row"
        );
        let (from, to) = end_rows(&lines[2], deepest);
        assert!(
            !ranked(from) && ranked(to),
            "added starts on the not-in-list row"
        );
    }

    #[test]
    fn moved_hits_carry_a_direction_mark_and_downward_lines_are_dashed() {
        let (lines, _) = slope_lines(&[
            row("up", Some(4), Some(1)),
            row("down", Some(1), Some(3)),
            row("same", Some(2), Some(2)),
            row("added", None, Some(5)),
            row("dropped", Some(5), None),
        ]);
        let marks: Vec<_> = lines.iter().map(movement_mark).collect();
        assert_eq!(
            marks,
            vec![
                Some("▲3".to_owned()),
                Some("▼2".to_owned()),
                None,
                Some("▲".to_owned()),
                None,
            ]
        );
        let dashes: Vec<_> = lines.iter().map(dashed).collect();
        assert_eq!(dashes, vec![false, true, false, false, true]);
    }

    #[test]
    fn up_and_down_differ_in_perceived_lightness_on_every_palette() {
        let mut failures = Vec::new();
        for theme in crate::theme::ColorTheme::ALL {
            let palette = theme.palette();
            let (success, warning, bg) = palette.trend_inputs();
            let (up, down) = trend_colors_for(success, warning, bg);
            let lightness = |c| crate::theme::oklab(c)[0];
            let gap = (lightness(up) - lightness(down)).abs();
            let name = theme.label();
            if gap < MIN_TREND_LIGHTNESS_GAP - 0.005 {
                failures.push(format!("{name}: OKLab ΔL {gap:.3}"));
            }
            // Away from the background: lighter on dark pages, darker on
            // light ones.
            let dark_page = lightness(bg) < 0.5;
            if dark_page != (lightness(down) > lightness(up)) {
                failures.push(format!("{name}: down is on the wrong side of up"));
            }
            // Both stay readable as the legend's text and as lines.
            for (what, colour) in [("up", up), ("down", down)] {
                let ratio = crate::theme::contrast_ratio(colour, bg);
                if ratio < 3.0 {
                    failures.push(format!("{name}: {what} {ratio:.2}:1 on the chart"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn legend_words_read_at_text_contrast_on_every_palette() {
        let mut failures = Vec::new();
        for theme in crate::theme::ColorTheme::ALL {
            let (success, warning, bg) = theme.palette().trend_inputs();
            let (up, down) = trend_colors_for(success, warning, bg);
            for (what, colour) in [("up", up), ("down", down)] {
                let ratio = crate::theme::contrast_ratio(legend_text_color(colour, bg), bg);
                if ratio < LEGEND_TEXT_CONTRAST {
                    failures.push(format!("{}: {what} legend {ratio:.2}:1", theme.label()));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        // A colour that already reads is left alone.
        let ink = gpui::hsla(0.0, 0.0, 0.1, 1.0);
        let page = gpui::hsla(0.0, 0.0, 1.0, 1.0);
        assert_eq!(legend_text_color(ink, page), ink);
    }

    /// The fifth critique: Graphite Dark's dashed down lines were pushed
    /// to near white, so a regression read as neutral and out-shouted the
    /// green up lines. Down keeps a warning hue on every palette, and on
    /// the dark ones it is the warning colour itself.
    #[test]
    fn down_lines_keep_reading_as_warnings() {
        let chroma = |c| {
            let [_, a, b] = crate::theme::oklab(c);
            (a * a + b * b).sqrt()
        };
        let mut failures = Vec::new();
        for theme in crate::theme::ColorTheme::ALL {
            let (success, warning, bg) = theme.palette().trend_inputs();
            let (_, down) = trend_colors_for(success, warning, bg);
            let name = theme.label();
            if chroma(down) < 0.06 {
                failures.push(format!("{name}: down is near grey ({:.3})", chroma(down)));
            }
            if (down.h - warning.h).abs() > 0.01 {
                failures.push(format!("{name}: down changed hue"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        let (success, warning, bg) = crate::theme::ColorTheme::GraphiteDark
            .palette()
            .trend_inputs();
        assert_eq!(trend_colors_for(success, warning, bg).1, warning);
    }

    #[test]
    fn colours_already_far_apart_are_kept() {
        let up = gpui::hsla(0.35, 0.7, 0.25, 1.0);
        let down = gpui::hsla(0.10, 0.9, 0.75, 1.0);
        let dark = gpui::hsla(0.0, 0.0, 0.1, 1.0);
        assert_eq!(trend_colors_for(up, down, dark), (up, down));
    }

    #[test]
    fn the_key_matches_the_marks_the_chart_draws() {
        let catalog: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../crates/sqlly-i18n/translations/en.json"
        ))
        .expect("English catalog parses");
        let key = |name: &str| {
            catalog["lance"]["search_lab"][name]["value"]
                .as_str()
                .expect("legend entry")
                .to_owned()
        };
        let (lines, _) = slope_lines(&[
            row("up", Some(4), Some(1)),
            row("down", Some(1), Some(4)),
            row("added", None, Some(2)),
        ]);
        let marks: Vec<String> = lines.iter().filter_map(movement_mark).collect();
        let (up, down) = (key("slope_legend_up"), key("slope_legend_down"));
        // The numbered marks appear in the key exactly as drawn...
        assert!(up.starts_with(&marks[0]), "{up} vs {}", marks[0]);
        assert!(down.starts_with(&marks[1]), "{down} vs {}", marks[1]);
        // ...and the bare ▲ on a new hit is explained, not promised a count.
        assert_eq!(marks[2], "▲");
        assert!(up.contains("▲ alone") && up.contains("new"), "{up}");
        assert!(!up.contains("by n places") && !down.contains("by n places"));
    }

    #[test]
    fn an_empty_ranking_draws_nothing() {
        assert_eq!(slope_lines(&[]), (Vec::new(), 0));
    }
}
