//! shadcn-style segmented control: a rounded muted track holding segments,
//! where the active segment is a raised pill on the canvas colour.
//!
//! [`segmented_control`] builds a whole switcher from `(value, label)` pairs.
//! Callers with richer segments (extra buttons, context menus) compose
//! [`segmented_track`] and [`segment_shell`] directly, and make the track a
//! keyboard stop with [`keyboard_track`].
//!
//! [`segmented_keys`] on a composed track makes a switcher a single tab
//! stop: Left/Right step the selection and Home/End jump to the ends, as in
//! a radio group.

use std::rc::Rc;

use gpui::{
    App, BoxShadow, ElementId, FocusHandle, FontWeight, KeyDownEvent, MouseButton, Window, div,
    point, prelude::*, px,
};

use crate::theme::Theme;
use crate::tooltip::AppTooltip as _;

/// The muted rounded container segments sit in (~3px inner padding).
pub fn segmented_track() -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_shrink_0()
        .gap(px(s(2.0)))
        .p(px(s(3.0)))
        .rounded(px(s(6.0)))
        .bg(Theme::segmented_track())
}

/// One segment. Active: raised pill ([`Theme::segment_active_fill`],
/// hairline border, small shadow). Inactive: dim text that brightens on
/// hover.
pub fn segment_shell(id: impl Into<ElementId>, is_active: bool) -> gpui::Stateful<gpui::Div> {
    let s = Theme::scaled;
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .h(px(s(22.0)))
        .px(px(s(10.0)))
        .rounded(px(s(4.0)))
        .border_1()
        .cursor_pointer()
        .font(Theme::ui_font())
        .text_size(px(Theme::font_size_ratio(0.9)))
        .font_weight(if is_active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .map(|d| {
            if is_active {
                d.bg(Theme::segment_active_fill())
                    .border_color(Theme::border())
                    .text_color(Theme::text())
                    .shadow(vec![BoxShadow {
                        color: gpui::black().opacity(0.08),
                        offset: point(px(0.0), px(1.0)),
                        blur_radius: px(2.0),
                        spread_radius: px(0.0),
                        inset: false,
                    }])
            } else {
                d.border_color(gpui::transparent_black())
                    .text_color(Theme::text_dim())
                    .hover(|st| st.text_color(Theme::text()))
            }
        })
}

/// A complete segmented switcher over `items`, highlighting `selected`.
pub fn segmented_control<T: Copy + PartialEq + 'static, L: Into<String>>(
    id: &'static str,
    items: impl IntoIterator<Item = (T, L)>,
    selected: T,
    on_select: impl Fn(T, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let on_select = Rc::new(on_select);
    let items: Vec<(T, L)> = items.into_iter().collect();
    let values: Vec<T> = items.iter().map(|(value, _)| *value).collect();
    let selected_index = values
        .iter()
        .position(|value| *value == selected)
        .unwrap_or_default();
    let on_key_select = on_select.clone();
    let track = segmented_track()
        .id(id)
        .children(items.into_iter().enumerate().map(|(i, (value, label))| {
            let on_select = on_select.clone();
            segment_shell(
                ElementId::NamedInteger(id.into(), i as u64),
                value == selected,
            )
            .child(label.into())
            .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                // A click selects without taking keyboard focus from
                // wherever it was, as a button press does.
                window.prevent_default();
                on_select(value, window, cx);
            })
        }));
    keyboard_track(
        track.focusable(),
        selected_index,
        values.len(),
        move |index, window, cx| {
            if let Some(value) = values.get(index).copied() {
                on_key_select(value, window, cx);
            }
        },
    )
}

/// Where a key press moves the selection of a strip of `len` segments whose
/// selected segment is `current`: Left/Right step and wrap, Home/End jump to
/// the ends. `None` for any other key, or when the selection would not move.
pub fn segment_key_target(key: &str, current: usize, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = current.min(len - 1);
    let target = match key {
        "right" => (current + 1) % len,
        "left" => (current + len - 1) % len,
        "home" => 0,
        "end" => len - 1,
        _ => return None,
    };
    (target != current).then_some(target)
}

/// Makes a segmented track one keyboard stop: Tab and Shift-Tab reach it as
/// a whole, Left/Right (wrapping) and Home/End select the neighbouring or
/// end segment straight away, and keyboard focus draws the app's focus ring
/// (the accent colour, inset like a focused tab's) around the track.
///
/// The caller makes the track focusable: `.focusable()` for an element-owned
/// handle, or `.track_focus(..)` with a handle built `.tab_stop(true)` when
/// it needs to focus or test the strip itself. Arrow keys with a modifier
/// pass through, so Alt+Left/Right bindings above the strip still work.
pub fn keyboard_track(
    track: gpui::Stateful<gpui::Div>,
    selected: usize,
    len: usize,
    on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let on_select = Rc::new(on_select);
    track
        .tab_stop(true)
        .focus_visible(|style| style.shadow(vec![focus_ring_shadow()]))
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            let modifiers = &event.keystroke.modifiers;
            if modifiers.alt
                || modifiers.control
                || modifiers.platform
                || modifiers.shift
                || modifiers.function
            {
                return;
            }
            let key = event.keystroke.key.as_str();
            if !matches!(key, "left" | "right" | "home" | "end") {
                return;
            }
            // The key belongs to the strip even when the selection is
            // already at the requested end.
            cx.stop_propagation();
            if let Some(target) = segment_key_target(key, selected, len) {
                on_select(target, window, cx);
            }
        })
}

/// The focus ring a keyboard-focused track wears: the theme's ring colour
/// (accent), two pixels drawn inside the track so it neither shifts the
/// layout nor gets clipped by the row it sits in.
fn focus_ring_shadow() -> BoxShadow {
    BoxShadow {
        color: Theme::accent(),
        offset: point(px(0.0), px(0.0)),
        blur_radius: px(0.0),
        spread_radius: px(2.0),
        inset: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_step_and_wrap_and_home_end_jump() {
        assert_eq!(segment_key_target("right", 0, 4), Some(1));
        assert_eq!(segment_key_target("right", 3, 4), Some(0), "wraps forward");
        assert_eq!(segment_key_target("left", 0, 4), Some(3), "wraps back");
        assert_eq!(segment_key_target("left", 2, 4), Some(1));
        assert_eq!(segment_key_target("home", 2, 4), Some(0));
        assert_eq!(segment_key_target("end", 1, 4), Some(3));
    }

    #[test]
    fn keys_that_do_not_move_the_selection_report_none() {
        assert_eq!(segment_key_target("home", 0, 4), None);
        assert_eq!(segment_key_target("end", 3, 4), None);
        assert_eq!(segment_key_target("right", 0, 1), None);
        assert_eq!(segment_key_target("up", 1, 4), None);
        assert_eq!(segment_key_target("right", 0, 0), None);
    }
}

/// Where a Left/Right/Home/End press moves the selection of a `len`-segment
/// control from `current`; `None` for other keys, at the ends, or when empty.
pub fn segment_step(len: usize, current: usize, key: &str) -> Option<usize> {
    let last = len.checked_sub(1)?;
    let current = current.min(last);
    let next = match key {
        "left" => current.checked_sub(1)?,
        "right" => current + 1,
        "home" => 0,
        "end" => last,
        _ => return None,
    };
    (next <= last && next != current).then_some(next)
}

/// Makes `track` a keyboard-focusable switcher over `len` segments with
/// `current` selected: one tab stop, an accent ring while focused, and
/// Left/Right/Home/End calling `on_select` with the new index.
pub fn segmented_keys(
    track: gpui::Stateful<gpui::Div>,
    focus: &FocusHandle,
    len: usize,
    current: usize,
    on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    track
        .track_focus(focus)
        .tab_stop(true)
        .border_1()
        .border_color(gpui::transparent_black())
        .focus_visible(|st| st.border_color(Theme::accent()))
        .on_key_down(move |ev: &KeyDownEvent, window, cx| {
            let ks = &ev.keystroke;
            if ks.modifiers.modified() {
                return;
            }
            if let Some(next) = segment_step(len, current, ks.key.as_str()) {
                on_select(next, window, cx);
                cx.stop_propagation();
            }
        })
}

/// One segment of [`segmented_tabs`]: its label and an optional tooltip.
pub struct SegmentItem {
    pub label: String,
    pub tooltip: Option<String>,
}

impl SegmentItem {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            tooltip: None,
        }
    }

    /// A wrapping tooltip shown on hover.
    pub fn tooltip(mut self, text: impl Into<String>) -> Self {
        self.tooltip = Some(text.into());
        self
    }
}

/// A segmented switcher addressed by index (the shape of the kit's
/// segmented `TabBar`), drawn with the app's raised-pill segments so the
/// selection reads raised in dark themes too.
pub fn segmented_tabs(
    id: &'static str,
    items: impl IntoIterator<Item = SegmentItem>,
    selected: usize,
    on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let on_select = std::rc::Rc::new(on_select);
    segmented_track()
        .id(id)
        .children(items.into_iter().enumerate().map(|(i, item)| {
            let on_select = on_select.clone();
            let segment =
                segment_shell(ElementId::NamedInteger(id.into(), i as u64), i == selected)
                    .whitespace_nowrap()
                    .child(item.label)
                    .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                        on_select(i, window, cx);
                    });
            match item.tooltip {
                Some(text) => segment.app_tooltip_wrapping(text),
                None => segment,
            }
        }))
}

#[cfg(test)]
mod step_tests {
    use super::segment_step;

    #[test]
    fn arrows_step_and_stop_at_the_ends() {
        assert_eq!(segment_step(3, 0, "right"), Some(1));
        assert_eq!(segment_step(3, 1, "left"), Some(0));
        assert_eq!(segment_step(3, 0, "left"), None);
        assert_eq!(segment_step(3, 2, "right"), None);
        assert_eq!(segment_step(3, 1, "home"), Some(0));
        assert_eq!(segment_step(3, 1, "end"), Some(2));
        assert_eq!(segment_step(3, 2, "end"), None);
        assert_eq!(segment_step(3, 1, "up"), None);
        assert_eq!(segment_step(0, 0, "right"), None);
    }
}
