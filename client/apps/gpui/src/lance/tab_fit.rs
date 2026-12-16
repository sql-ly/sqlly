//! Lance tab strips that fit their width. A strip measures its tabs after
//! each frame; when they no longer fit, the tabs that do stay in the row
//! (always including the selected one) and the rest move into a "More ▾"
//! menu at the end of the row. The section strip first drops the group
//! switch's shortcut hints before it hides any section, and when even the
//! selected tab and More have no room beside the compact switch, the switch
//! moves onto its own row above the tabs. A strip's note (see
//! [`FitTabBar::note`]) takes whatever room the tabs leave free and moves
//! onto its own line under the strip when that room gets too small.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Bounds, ElementId, IntoElement, ParentElement, Pixels, RenderOnce,
    ScrollHandle, SharedString, Styled, Window, canvas, div, px,
};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::tab::{Tab, TabBar};

use crate::lance::theme::Theme;

/// What a strip measured on its last frame, in points.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct StripMeasure {
    /// Each tab's width; `None` until the tab has been laid out once.
    pub widths: Vec<Option<f32>>,
    /// Space between two tabs.
    pub gap: f32,
    /// Inset before the first tab (the strip keeps the same after the last).
    pub lead: f32,
    /// Width the tabs and the More button share (the More button sits in
    /// the tabs' area, after the last tab).
    pub room: f32,
    /// The More button's width.
    pub more: f32,
}

impl StripMeasure {
    /// Width `count` tabs measuring `sum` together need, with one spare gap
    /// for the bar's trailing spacer.
    fn need(&self, count: usize, sum: f32) -> f32 {
        2.0 * self.lead + sum + self.gap * count as f32
    }

    /// Width every tab needs, or `None` while one is unmeasured.
    pub fn need_all(&self) -> Option<f32> {
        let sum = self.widths.iter().copied().sum::<Option<f32>>()?;
        Some(self.need(self.widths.len(), sum))
    }
}

/// The tabs that stay in the row: `None` when every tab fits (or the strip
/// has not been measured yet), otherwise the indices in strip order, with
/// the rest going into the More menu. The selected tab always stays; the
/// others fill the remaining room from the start of the strip.
pub(crate) fn fit_tabs(measure: &StripMeasure, selected: Option<usize>) -> Option<Vec<usize>> {
    if measure.room <= 0.0 {
        return None;
    }
    let need_all = measure.need_all()?;
    if need_all <= measure.room {
        return None;
    }
    let widths = measure
        .widths
        .iter()
        .map(|width| width.unwrap_or_default())
        .collect::<Vec<_>>();
    let budget = measure.room - measure.more;
    let mut visible = Vec::new();
    let mut sum = 0.0;
    if let Some(selected) = selected.filter(|selected| *selected < widths.len()) {
        visible.push(selected);
        sum += widths[selected];
    }
    for (index, width) in widths.iter().enumerate() {
        if visible.contains(&index) {
            continue;
        }
        if measure.need(visible.len() + 1, sum + width) > budget {
            break;
        }
        visible.push(index);
        sum += width;
    }
    visible.sort_unstable();
    Some(visible)
}

/// Whether the section strip drops the group switch's shortcut hints: only
/// when the tabs would not all fit beside the full switch. `full_room` is
/// the room the tabs had (or would have) beside the switch with its hints.
pub(crate) fn compact_prefix(measure: &StripMeasure, full_room: Option<f32>) -> bool {
    match (full_room, measure.need_all()) {
        (Some(room), Some(need)) => need > room,
        _ => false,
    }
}

/// Where a strip's note goes this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum NotePlace {
    /// Not placed yet (the strip has not been measured).
    Pending,
    /// In the row after the tabs, at most this wide.
    Inline(f32),
    /// On its own line under the strip.
    Below,
}

/// A note narrower than this says too little to stay in the row.
const MIN_INLINE_NOTE: f32 = 140.0;

/// Where the note goes: in the row while every tab fits beside it with at
/// least [`MIN_INLINE_NOTE`] to spare (it may take all of the spare room),
/// under the strip otherwise. `row_room` is the room the tabs and the note
/// share.
pub(crate) fn place_note(measure: &StripMeasure, row_room: f32) -> NotePlace {
    let Some(need) = measure.need_all() else {
        return NotePlace::Pending;
    };
    let spare = row_room - need;
    if row_room > 0.0 && spare >= Theme::scaled(MIN_INLINE_NOTE) {
        NotePlace::Inline(spare.floor())
    } else {
        NotePlace::Below
    }
}

/// Whether the prefix moves onto its own row: even compact, it leaves too
/// little room for the selected tab plus More (when More is needed at
/// all). `compact_room` is the room the tabs had beside the compact prefix.
pub(crate) fn stack_prefix(
    measure: &StripMeasure,
    selected: Option<usize>,
    compact_room: f32,
) -> bool {
    // The compact prefix alone fills the row: no tab fits beside it.
    if compact_room <= 0.0 {
        return !measure.widths.is_empty() && measure.need_all().is_some();
    }
    let mut beside = measure.clone();
    beside.room = compact_room;
    suffix_gives_way(&beside, selected)
}

/// What one frame of a strip shows.
#[derive(Debug, Clone, PartialEq)]
struct FitLayout {
    compact: bool,
    stacked: bool,
    visible: Option<Vec<usize>>,
    note: NotePlace,
}

/// Measurements kept across frames, per strip.
#[derive(Default)]
struct FitState {
    widths: HashMap<SharedString, f32>,
    gap: f32,
    lead: f32,
    room: f32,
    more: Option<f32>,
    /// Bar width minus the room the tabs and the note share, with the full
    /// prefix, the compact prefix and the prefix on its own row; constant
    /// while the prefix and suffix keep their size, so the room in each
    /// layout can be worked out while another one shows.
    full_prefix_offset: Option<f32>,
    compact_prefix_offset: Option<f32>,
    stacked_offset: Option<f32>,
    /// The width the note took in the row on the last frame (0 when it was
    /// not in the row).
    note_width: f32,
    bar: f32,
    /// Bar right edge minus the tabs' viewport right edge, with the
    /// caller's suffix shown and with it hidden: the difference is the room
    /// the suffix takes.
    tail_with_suffix: Option<f32>,
    tail_without_suffix: Option<f32>,
    /// The suffix gave way because the selected tab and More did not fit
    /// beside it.
    suffix_hidden: bool,
    scroll: ScrollHandle,
}

impl FitState {
    fn measure(&self, labels: &[SharedString]) -> StripMeasure {
        StripMeasure {
            widths: labels
                .iter()
                .map(|label| self.widths.get(label).copied())
                .collect(),
            gap: self.gap,
            lead: self.lead,
            room: self.room,
            more: self
                .more
                .unwrap_or_else(|| Theme::scaled(ESTIMATED_MORE_WIDTH)),
        }
    }

    /// The layout for this frame.
    fn decide(
        &self,
        labels: &[SharedString],
        selected: Option<usize>,
        has_prefix: bool,
        has_note: bool,
    ) -> FitLayout {
        let mut measure = self.measure(labels);
        // The room the tabs and the note share in the layout last shown.
        let shown_room = measure.room + self.note_width;
        let room_with = |offset: Option<f32>| offset.map(|offset| self.bar - offset);
        let full_room = room_with(self.full_prefix_offset);
        let compact = has_prefix && compact_prefix(&measure, full_room);
        let stacked = compact
            && room_with(self.compact_prefix_offset)
                .is_some_and(|room| stack_prefix(&measure, selected, room));
        let row_room = match (compact, stacked) {
            (_, true) => room_with(self.stacked_offset),
            (true, false) => room_with(self.compact_prefix_offset),
            (false, false) => full_room.filter(|_| has_prefix),
        }
        .unwrap_or(shown_room);
        let note = if has_note {
            place_note(&measure, row_room)
        } else {
            NotePlace::Pending
        };
        measure.room = match note {
            NotePlace::Inline(width) => row_room - width,
            NotePlace::Pending | NotePlace::Below => row_room,
        };
        let visible = match note {
            // The note only stays in the row while every tab fits.
            NotePlace::Inline(_) => None,
            NotePlace::Pending | NotePlace::Below => fit_tabs(&measure, selected),
        };
        FitLayout {
            compact,
            stacked,
            visible,
            note,
        }
    }

    /// Whether the caller's suffix gives way: only when the row could not
    /// hold even the selected tab and More beside it. Worked out from the
    /// room the tabs have with the suffix shown, so hiding it does not
    /// change the answer on the next frame.
    fn hide_suffix(&self, labels: &[SharedString], selected: Option<usize>) -> bool {
        let mut measure = self.measure(labels);
        if self.suffix_hidden {
            match (self.tail_with_suffix, self.tail_without_suffix) {
                (Some(with), Some(without)) => measure.room -= (with - without).max(0.0),
                _ => return true,
            }
        }
        suffix_gives_way(&measure, selected)
    }
}

/// Whether a strip measured with its suffix shown has too little room for
/// the selected tab plus More (when More is needed at all).
pub(crate) fn suffix_gives_way(measure: &StripMeasure, selected: Option<usize>) -> bool {
    if measure.room <= 0.0 || fit_tabs(measure, selected).is_none() {
        return false;
    }
    let Some(width) = selected.and_then(|index| measure.widths.get(index).copied().flatten())
    else {
        return false;
    };
    measure.need(1, width) > measure.room - measure.more
}

/// Used until the More button has been laid out once.
const ESTIMATED_MORE_WIDTH: f32 = 72.0;

type ClickHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

/// An underline tab strip that moves the tabs it has no room for into a
/// "More ▾" menu. Indices passed to `on_click` and `selected` are always
/// the full strip's.
#[derive(IntoElement)]
pub(crate) struct FitTabBar {
    id: SharedString,
    labels: Vec<SharedString>,
    selected: Option<usize>,
    small: bool,
    inset: f32,
    more_label: SharedString,
    on_click: ClickHandler,
    prefix: Option<Box<dyn FnOnce(bool) -> AnyElement>>,
    suffix: Option<AnyElement>,
    note: Option<NoteBuilder>,
}

type NoteBuilder = Box<dyn FnOnce(bool) -> AnyElement>;

impl FitTabBar {
    pub(crate) fn new(
        id: impl Into<SharedString>,
        labels: impl IntoIterator<Item = impl Into<SharedString>>,
        selected: usize,
        more_label: impl Into<SharedString>,
        on_click: impl Fn(&usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        let labels = labels.into_iter().map(Into::into).collect::<Vec<_>>();
        Self {
            id: id.into(),
            selected: (selected < labels.len()).then_some(selected),
            labels,
            small: false,
            inset: Theme::scaled(12.0),
            more_label: more_label.into(),
            on_click: Rc::new(on_click),
            prefix: None,
            suffix: None,
            note: None,
        }
    }

    /// One size smaller (the inner tab rows).
    pub(crate) fn small(mut self) -> Self {
        self.small = true;
        self
    }

    /// The element before the tabs, built for the full (`false`) or the
    /// compact (`true`) strip.
    pub(crate) fn prefix(mut self, prefix: impl FnOnce(bool) -> AnyElement + 'static) -> Self {
        self.prefix = Some(Box::new(prefix));
        self
    }

    /// A short note after the tabs that takes the room they leave free
    /// (ellipsized, so it should carry a tooltip with the whole text), or
    /// sits on its own line under the strip when that room is too small.
    /// The builder gets `true` for the row (keep it on one line) and
    /// `false` for the line under the strip (it may wrap). Not combined
    /// with [`Self::suffix`].
    pub(crate) fn note(mut self, note: impl FnOnce(bool) -> AnyElement + 'static) -> Self {
        self.note = Some(Box::new(note));
        self
    }

    /// The element after the tabs (and after the More button).
    pub(crate) fn suffix(mut self, suffix: impl IntoElement) -> Self {
        self.suffix = Some(suffix.into_any_element());
        self
    }
}

impl RenderOnce for FitTabBar {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(
            ElementId::Name(format!("{}-fit", self.id).into()),
            cx,
            |_, _| FitState::default(),
        );
        let has_prefix = self.prefix.is_some();
        let has_note = self.note.is_some();
        let layout = state
            .read(cx)
            .decide(&self.labels, self.selected, has_prefix, has_note);
        let FitLayout {
            compact,
            stacked,
            visible,
            note: note_place,
        } = layout.clone();
        let hide_suffix =
            self.suffix.is_some() && state.read(cx).hide_suffix(&self.labels, self.selected);
        let has_suffix = self.suffix.is_some();
        let scroll = state.read(cx).scroll.clone();
        let shown: Vec<usize> = visible
            .clone()
            .unwrap_or_else(|| (0..self.labels.len()).collect());
        let hidden: Vec<usize> = (0..self.labels.len())
            .filter(|index| !shown.contains(index))
            .collect();
        let more_shown = !hidden.is_empty();
        let view = window.current_view();

        let more = more_shown.then(|| {
            let items = hidden
                .iter()
                .map(|index| (*index, self.labels[*index].clone()))
                .collect::<Vec<_>>();
            let on_click = self.on_click.clone();
            Button::new(ElementId::Name(format!("{}-more", self.id).into()))
                .ghost()
                .small()
                // Whole points, so the strip's height stays on the point
                // grid (see `lance::theme`).
                .h(px(Theme::scaled(24.0)))
                .label(self.more_label.clone())
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu, _, _| {
                    for (index, label) in &items {
                        let on_click = on_click.clone();
                        let index = *index;
                        menu = menu.item(
                            PopupMenuItem::new(label.clone())
                                .on_click(move |_, window, cx| on_click(&index, window, cx)),
                        );
                    }
                    menu
                })
                .anchor(gpui::Anchor::TopRight)
        });

        // The note in the row: capped to the room the tabs leave free and
        // measured, so the next frame knows how much room it took.
        let inline_note = match note_place {
            NotePlace::Inline(width) => self.note.take().map(|note| {
                let measured = state.clone();
                div()
                    .flex_shrink_0()
                    .min_w_0()
                    .max_w(px(width))
                    .overflow_hidden()
                    .pr(px(Theme::scaled(12.0)))
                    .relative()
                    .child(note(true))
                    .child(
                        canvas(
                            move |bounds: Bounds<Pixels>, _, cx| {
                                measured.update(cx, |state, _| {
                                    state.note_width = f32::from(bounds.size.width);
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
                    .into_any_element()
            }),
            _ => None,
        };
        let note_below = match note_place {
            NotePlace::Below => self.note.take().map(|note| {
                div()
                    .px(px(self.inset))
                    .pt(px(Theme::scaled(4.0)))
                    .pb(px(Theme::scaled(4.0)))
                    .child(note(false))
                    .into_any_element()
            }),
            _ => None,
        };
        let suffix = self.suffix.filter(|_| !hide_suffix).or(inline_note);
        let (prefix_row, prefix_inline) = match self.prefix {
            Some(prefix) if stacked => (
                Some(
                    div()
                        .px(px(self.inset))
                        // Whole points, so the stacked prefix and every row
                        // under it stay on the pixel grid.
                        .pt(px(Theme::scaled(4.0).round()))
                        .child(prefix(true))
                        .into_any_element(),
                ),
                None,
            ),
            Some(prefix) => (None, Some(prefix(compact))),
            None => (None, None),
        };

        let on_click = self.on_click.clone();
        let positions = shown.clone();
        let bar = TabBar::new(ElementId::Name(self.id.clone()))
            .underline()
            .when(self.small, |bar| bar.small())
            .px(px(self.inset))
            .track_scroll(&scroll)
            .when_some(prefix_inline, |bar, prefix| bar.prefix(prefix))
            // The More button rides right after the last tab, inside the
            // tabs' own area (the bar keeps that slot only while it has a
            // suffix), so a caller's suffix keeps its layout.
            .suffix(suffix.unwrap_or_else(|| div().into_any_element()))
            .when_some(more, |bar, more| bar.last_empty_space(more))
            .selected_index(
                self.selected
                    .and_then(|selected| shown.iter().position(|index| *index == selected))
                    .unwrap_or(shown.len()),
            )
            .on_click(move |position, window, cx| {
                if let Some(index) = positions.get(*position) {
                    on_click(index, window, cx);
                }
            })
            .children(
                shown
                    .iter()
                    .map(|index| Tab::new().label(self.labels[*index].clone())),
            );

        let labels = self.labels;
        let selected = self.selected;
        let rendered = (layout, hide_suffix);
        let note_inline = matches!(note_place, NotePlace::Inline(_));
        let strip = div().relative().w_full().child(bar).child(
            canvas(
                move |bounds: Bounds<Pixels>, window, cx| {
                    let next = state.update(cx, |state, _| {
                        let viewport = scroll.bounds();
                        let items = (0..shown.len())
                            .filter_map(|position| scroll.bounds_for_item(position))
                            .collect::<Vec<_>>();
                        for (position, item) in items.iter().enumerate() {
                            state.widths.insert(
                                labels[shown[position]].clone(),
                                f32::from(item.size.width),
                            );
                        }
                        if let [first, second, ..] = items.as_slice() {
                            state.gap = f32::from(second.left() - first.right()).max(0.0);
                        }
                        if let Some(first) = items.first() {
                            state.lead = f32::from(first.left() - viewport.left()).max(0.0);
                        }
                        if more_shown && let Some(more) = scroll.bounds_for_item(shown.len()) {
                            state.more = Some(f32::from(more.size.width));
                        }
                        state.room = f32::from(viewport.size.width);
                        state.bar = f32::from(bounds.size.width);
                        if !note_inline {
                            state.note_width = 0.0;
                        }
                        let offset = state.bar - state.room - state.note_width;
                        if has_prefix {
                            match (compact, stacked) {
                                (_, true) => state.stacked_offset = Some(offset),
                                (true, false) => state.compact_prefix_offset = Some(offset),
                                (false, false) => state.full_prefix_offset = Some(offset),
                            }
                        }
                        let tail = f32::from(bounds.right() - viewport.right()).max(0.0);
                        if hide_suffix {
                            state.tail_without_suffix = Some(tail);
                        } else if has_suffix {
                            state.tail_with_suffix = Some(tail);
                        }
                        state.suffix_hidden = hide_suffix;
                        let layout = state.decide(&labels, selected, has_prefix, has_note);
                        let hide = has_suffix && state.hide_suffix(&labels, selected);
                        (layout, hide)
                    });
                    if next != rendered {
                        window.on_next_frame(move |_, cx| cx.notify(view));
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
        div()
            .w_full()
            .flex()
            .flex_col()
            .children(prefix_row)
            .child(strip)
            .children(note_below)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(widths: &[f32], room: f32) -> StripMeasure {
        StripMeasure {
            widths: widths.iter().copied().map(Some).collect(),
            gap: 4.0,
            lead: 2.0,
            room,
            more: 70.0,
        }
    }

    #[test]
    fn every_tab_shows_while_the_strip_fits() {
        // 2·2 + 300 + 4 gaps of 4 = 320.
        assert_eq!(
            fit_tabs(&measure(&[60.0, 140.0, 80.0, 20.0], 320.0), Some(0)),
            None
        );
    }

    #[test]
    fn an_unmeasured_strip_shows_every_tab() {
        let mut strip = measure(&[60.0, 140.0], 10.0);
        strip.widths[1] = None;
        assert_eq!(fit_tabs(&strip, Some(0)), None);
        assert_eq!(fit_tabs(&measure(&[60.0], 0.0), Some(0)), None);
    }

    #[test]
    fn the_tabs_that_do_not_fit_move_into_more() {
        // Retrieve at 1080 wide: Search, Retrieval Detective and Search Lab
        // fit beside More; Index Autopsy goes into the menu.
        let strip = measure(&[60.0, 140.0, 90.0, 110.0], 400.0);
        assert_eq!(fit_tabs(&strip, Some(1)), Some(vec![0, 1, 2]));
    }

    #[test]
    fn the_selected_tab_always_stays_in_the_row() {
        let strip = measure(&[60.0, 140.0, 90.0, 110.0], 400.0);
        // Index Autopsy selected: it keeps its place, the strip fills from
        // the start with what still fits, and the rest go into More.
        assert_eq!(fit_tabs(&strip, Some(3)), Some(vec![0, 1, 3]));
        // Even with no room at all, the selected tab shows.
        let tight = measure(&[60.0, 140.0, 90.0, 110.0], 75.0);
        assert_eq!(fit_tabs(&tight, Some(2)), Some(vec![2]));
    }

    #[test]
    fn a_strip_with_nothing_selected_can_move_every_tab_into_more() {
        let tight = measure(&[60.0, 140.0], 75.0);
        assert_eq!(fit_tabs(&tight, None), Some(vec![]));
    }

    #[test]
    fn the_suffix_gives_way_only_when_the_selected_tab_and_more_cannot_fit() {
        let widths = [60.0, 140.0, 90.0, 110.0];
        // Every tab fits: nothing gives way.
        assert!(!suffix_gives_way(&measure(&widths, 500.0), Some(3)));
        // Some tabs go into More, but the selected one fits beside it.
        assert!(!suffix_gives_way(&measure(&widths, 200.0), Some(3)));
        // 2·2 + 110 + 4 = 118 needed, 180 − 70 = 110 left beside More.
        assert!(suffix_gives_way(&measure(&widths, 180.0), Some(3)));
        assert!(!suffix_gives_way(&measure(&widths, 180.0), None));
    }

    #[test]
    fn the_shortcut_hints_go_before_any_section_does() {
        let strip = measure(&[60.0, 140.0, 90.0, 110.0], 0.0);
        // 2·2 + 400 + 16 = 420 needed.
        assert!(!compact_prefix(&strip, Some(420.0)));
        assert!(compact_prefix(&strip, Some(419.0)));
        // Unknown until the full switch has been measured once.
        assert!(!compact_prefix(&strip, None));
    }

    #[test]
    fn the_note_takes_the_room_the_tabs_leave_free() {
        // 2·2 + 400 + 16 = 420 needed; 700 shared leaves 280 for the note.
        let strip = measure(&[60.0, 140.0, 90.0, 110.0], 0.0);
        assert_eq!(place_note(&strip, 700.0), NotePlace::Inline(280.0));
        // Too little spare room: the note moves under the strip.
        assert_eq!(place_note(&strip, 500.0), NotePlace::Below);
        let mut unmeasured = strip.clone();
        unmeasured.widths[0] = None;
        assert_eq!(place_note(&unmeasured, 700.0), NotePlace::Pending);
    }

    #[test]
    fn the_prefix_moves_to_its_own_row_only_when_the_selected_tab_and_more_cannot_fit() {
        let strip = measure(&[60.0, 140.0, 90.0, 110.0], 0.0);
        // Some tabs go into More, but the selected one fits beside it.
        assert!(!stack_prefix(&strip, Some(3), 200.0));
        // Every tab fits.
        assert!(!stack_prefix(&strip, Some(3), 500.0));
        // 118 needed beside More, 180 − 70 = 110 left.
        assert!(stack_prefix(&strip, Some(3), 180.0));
        // The compact prefix is wider than the bar: nothing fits beside it.
        assert!(stack_prefix(&strip, Some(3), 0.0));
        assert!(stack_prefix(&strip, Some(3), -40.0));
        // Not measured yet: stay in the row until the tabs are.
        assert!(!stack_prefix(&StripMeasure::default(), Some(0), -40.0));
    }
}
