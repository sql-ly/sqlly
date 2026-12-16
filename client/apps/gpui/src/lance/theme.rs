//! The app theme as the Lance views use it: [`crate::theme::Theme`] with
//! every colour and font forwarded unchanged, and one difference,
//! [`Theme::scaled`], which rounds to whole points.
//!
//! Why: the app's `scaled` multiplies by 1.15, so most spacing comes out
//! fractional (2 → 2.3, 4 → 4.6, 10 → 11.5). gpui snaps each length to a
//! device pixel, which on a Retina display is half a point, so a control
//! under an odd number of those gaps starts halfway between two points.
//! On the Retina screen that is still crisp, but any 2x-to-1x reduction
//! of the window (the published screenshots, a 1x screen share) spreads
//! its 1-point edge over two pixels at half strength: the fifth Lance
//! critique measured the same select crisp and 30 points tall in one row
//! and blurred and 31 tall in the next. Whole-point spacing keeps Lance's
//! controls on the point grid.
//!
//! Text lines are the other half-point source: gpui gives text a line
//! box of 1.618 times its font size, snapped to a device pixel, so the
//! 0.8 labels (11.96 points, a 19.35 line) take 19.5 points. Here
//! [`Theme::font_size_ratio`] and [`Theme::font_size`] nudge a size by at
//! most 0.31 points when its line would otherwise end on a half point.
//!
//! The Lance modules import this `Theme` in place of the app's, so their
//! `Theme::scaled` and font-size calls get the rounding without touching
//! each call. Chart geometry, strokes and painted font sizes, which are
//! not laid out, use [`Theme::scaled_exact`].

use gpui::Hsla;

pub(crate) struct Theme;

/// `v` points rounded to the nearest whole point.
pub(crate) fn whole_points(v: f32) -> f32 {
    v.round()
}

/// `size` itself when gpui's default line box for it (golden ratio times
/// the size, snapped to a half point on a Retina screen) is a whole
/// number of points; otherwise the nearest size whose line box is.
pub(crate) fn whole_line_font_size(size: f32) -> f32 {
    let line = size * std::f32::consts::GOLDEN_RATIO;
    let retina_line = (line * 2.0).round() / 2.0;
    if retina_line.fract() == 0.0 {
        size
    } else {
        line.round() / std::f32::consts::GOLDEN_RATIO
    }
}

macro_rules! forward_colors {
    ($($name:ident),* $(,)?) => {
        impl Theme {
            $(
                #[allow(dead_code)]
                #[inline]
                pub fn $name() -> Hsla {
                    crate::theme::Theme::$name()
                }
            )*
        }
    };
}

forward_colors!(
    selection_fill,
    selection_hover_fill,
    bg,
    panel_bg,
    sidebar_bg,
    tab_strip_bg,
    border,
    control_border,
    disabled_control_border,
    disabled_control_fill,
    border_hover,
    row_hover,
    text,
    text_dim,
    match_highlight,
    match_highlight_text,
    text_disabled,
    accent,
    underline_accent,
    input_bg,
    popover_bg,
    selection,
    cursor,
    row_alt,
    error,
    warning,
    info,
    success,
    popup_bg,
    popup_border,
    scrim,
);

#[allow(dead_code)]
impl Theme {
    /// `v` points at the app's scale, rounded to whole points (see the
    /// module notes). Use it for padding, gaps, widths and heights.
    pub fn scaled(v: f32) -> f32 {
        whole_points(crate::theme::Theme::scaled(v))
    }

    /// `v` points at the app's scale, unrounded: for painted chart
    /// geometry, stroke widths and font sizes, where a fraction of a
    /// point is meant and nothing is laid out on the point grid.
    pub fn scaled_exact(v: f32) -> f32 {
        crate::theme::Theme::scaled(v)
    }

    /// The interface font size, nudged so its text lines are whole points
    /// tall (see the module notes).
    pub fn font_size() -> f32 {
        whole_line_font_size(crate::theme::Theme::font_size())
    }

    /// A fraction of the interface font size, nudged so its text lines are
    /// whole points tall (see the module notes).
    pub fn font_size_ratio(ratio: f32) -> f32 {
        whole_line_font_size(crate::theme::Theme::font_size_ratio(ratio))
    }

    pub fn font_family() -> String {
        crate::theme::Theme::font_family()
    }

    pub fn editor_font_family() -> String {
        crate::theme::Theme::editor_font_family()
    }

    pub fn ui_font() -> gpui::Font {
        crate::theme::Theme::ui_font()
    }

    pub fn categorical(index: usize) -> Hsla {
        crate::theme::Theme::categorical(index)
    }

    pub fn ink_on(fill: Hsla) -> Hsla {
        crate::theme::Theme::ink_on(fill)
    }

    pub fn selection_fg(selected: bool, resting: Hsla) -> Hsla {
        crate::theme::Theme::selection_fg(selected, resting)
    }

    /// The label of a disabled Lance button. gpui-component paints it as
    /// the muted ink at half opacity, which the sixth critique measured at
    /// 2.35 to 2.75:1; this is the quietest blend of the dim ink that keeps
    /// [`DISABLED_LABEL_CONTRAST`] on the canvas, the panel and the input
    /// fill, so the label still reads as unavailable but can be read.
    ///
    /// Cached per active palette tuple so the 26-step contrast search does not
    /// repeat on every disabled button render.
    pub fn disabled_label() -> Hsla {
        let dim = Self::text_dim();
        let bg = Self::bg();
        let panel = Self::panel_bg();
        let input = Self::input_bg();
        let key = [
            dim.h.to_bits(),
            dim.s.to_bits(),
            dim.l.to_bits(),
            dim.a.to_bits(),
            bg.h.to_bits(),
            bg.s.to_bits(),
            bg.l.to_bits(),
            bg.a.to_bits(),
            panel.h.to_bits(),
            panel.s.to_bits(),
            panel.l.to_bits(),
            panel.a.to_bits(),
            input.h.to_bits(),
            input.s.to_bits(),
            input.l.to_bits(),
            input.a.to_bits(),
        ];
        thread_local! {
            static CACHE: std::cell::Cell<Option<([u32; 16], Hsla)>> =
                const { std::cell::Cell::new(None) };
        }
        CACHE.with(|cache| {
            if let Some((cached_key, color)) = cache.get()
                && cached_key == key
            {
                return color;
            }
            let color = fitted_disabled_label(dim, panel, &[bg, panel, input]);
            cache.set(Some((key, color)));
            color
        })
    }
}

/// The contrast a disabled label keeps on every surface it is drawn on:
/// WCAG asks nothing of disabled text, so this is the 3:1 floor for
/// findable controls plus a margin for a primary button's faint tint.
pub(crate) const DISABLED_LABEL_CONTRAST: f32 = 3.2;

/// `ink` composited over `backdrop` at `alpha`, in sRGB.
fn blend(ink: Hsla, backdrop: Hsla, alpha: f32) -> Hsla {
    let f: gpui::Rgba = ink.into();
    let b: gpui::Rgba = backdrop.into();
    let lerp = |x: f32, y: f32| x * alpha + y * (1.0 - alpha);
    gpui::Rgba {
        r: lerp(f.r, b.r),
        g: lerp(f.g, b.g),
        b: lerp(f.b, b.b),
        a: 1.0,
    }
    .into()
}

/// The faintest blend of `ink` over `backdrop`, from the half strength
/// gpui-component paints up to `ink` itself, that keeps
/// [`DISABLED_LABEL_CONTRAST`] on each of `surfaces`.
pub(crate) fn fitted_disabled_label(ink: Hsla, backdrop: Hsla, surfaces: &[Hsla]) -> Hsla {
    let clears = |c: Hsla| {
        surfaces
            .iter()
            .all(|s| crate::theme::contrast_ratio(c, *s) >= DISABLED_LABEL_CONTRAST)
    };
    (25..=50)
        .map(|step| blend(ink, backdrop, step as f32 / 50.0))
        .find(|c| clears(*c))
        .unwrap_or(ink)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sixth critique measured disabled labels at 2.35 to 2.75:1.
    /// The fitted label clears the floor on light and dark surfaces and
    /// stays quieter than the dim ink an enabled caption uses.
    #[test]
    fn disabled_labels_clear_three_to_one_and_stay_quieter_than_dim() {
        let rgb = |hex: u32| -> Hsla { gpui::rgb(hex).into() };
        let cases = [
            // Light: white canvas and input, a near-white panel.
            (
                rgb(0x5F6368),
                rgb(0xF7F7F8),
                [rgb(0xFFFFFF), rgb(0xF7F7F8), rgb(0xFFFFFF)],
            ),
            // Graphite Dark: near-black canvas, panel and input.
            (
                rgb(0xA0A0A0),
                rgb(0x252525),
                [rgb(0x1E1E1E), rgb(0x252525), rgb(0x2F2F2F)],
            ),
        ];
        for (dim, panel, surfaces) in cases {
            let label = fitted_disabled_label(dim, panel, &surfaces);
            for surface in surfaces {
                let ratio = crate::theme::contrast_ratio(label, surface);
                assert!(
                    ratio >= DISABLED_LABEL_CONTRAST,
                    "{ratio:.2} on {surface:?}"
                );
                assert!(
                    ratio <= crate::theme::contrast_ratio(dim, surface) + 0.01,
                    "louder than the dim ink"
                );
            }
            // Never quieter than what gpui-component paints.
            let stock = blend(dim, panel, 0.5);
            assert!(
                crate::theme::contrast_ratio(label, panel)
                    >= crate::theme::contrast_ratio(stock, panel) - 0.01
            );
        }
        // Whatever palette is active, the label meets the floor or is the
        // dim ink itself.
        let live = Theme::disabled_label();
        assert!(
            live == Theme::text_dim()
                || [Theme::bg(), Theme::panel_bg(), Theme::input_bg()]
                    .iter()
                    .all(|s| crate::theme::contrast_ratio(live, *s) >= DISABLED_LABEL_CONTRAST)
        );
    }

    #[test]
    fn lance_spacing_lands_on_whole_points() {
        for v in [
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 12.0, 16.0, 70.0, 190.0,
        ] {
            let scaled = Theme::scaled(v);
            assert_eq!(scaled, scaled.trunc(), "scaled({v}) = {scaled}");
            assert!(
                (scaled - crate::theme::Theme::scaled(v)).abs() <= 0.5,
                "scaled({v}) strays from the app scale"
            );
        }
        assert_eq!(Theme::scaled_exact(10.0), crate::theme::Theme::scaled(10.0));
    }

    /// The fifth critique's labels: 11.96-point text took a 19.5-point
    /// line on a Retina screen, so every control under one sat half a
    /// point off the grid.
    #[test]
    fn lance_text_lines_are_whole_points_tall() {
        let retina_line = |size: f32| {
            let line = size * std::f32::consts::GOLDEN_RATIO;
            (line * 2.0).round() / 2.0
        };
        assert_eq!(retina_line(11.96), 19.5, "the measured label line");
        for base in [11.0_f32, 12.0, 13.0, 14.0, 16.0] {
            for ratio in [0.72, 0.8, 0.82, 0.85, 0.9, 0.92, 1.0, 1.1, 1.3] {
                let size = base * 1.15 * ratio;
                let nudged = whole_line_font_size(size);
                assert_eq!(retina_line(nudged).fract(), 0.0, "{size} -> {nudged}");
                assert!((nudged - size).abs() <= 0.31, "{size} -> {nudged}");
            }
        }
        // A size whose line is already whole is left alone.
        assert_eq!(whole_line_font_size(14.95), 14.95);
    }
}
