//! Deep links into the Settings dialog: open a pane scrolled so one of its
//! sections sits at the top, with that section briefly highlighted.
//!
//! An anchor names a pane and the translation key of a section header on it.
//! Any `section_header` is a target without extra wiring: while an anchor is
//! pending, the header whose text equals the key's text in the active
//! language carries a marker that scrolls the pane until the header is at
//! the top. The string form, `Pane#section.key`, lets callers that cannot
//! name `PreferencesPane` (other views, via the `OpenSettingsAt` action)
//! pass an anchor too.

use super::*;
use gpui::{Bounds, Pixels, canvas};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

/// How long the target section stays highlighted after the jump.
const HIGHLIGHT_FOR: Duration = Duration::from_millis(1800);

/// Frames the scroll marker keeps re-aligning the header, in case the pane
/// above it is still settling (first frame of a fresh dialog, async rows).
const ALIGN_FRAMES: u8 = 6;

/// A section inside a Settings pane that the dialog can be opened at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsAnchor {
    pub pane: PreferencesPane,
    /// Translation key of the section header, e.g.
    /// `settings.ai.section_header.media_search_encoder`. Empty means the
    /// top of the pane.
    pub section_key: String,
}

impl SettingsAnchor {
    /// Separates the pane from the section key in the string form.
    pub const SEPARATOR: char = '#';

    pub fn new(pane: PreferencesPane, section_key: impl Into<String>) -> Self {
        Self {
            pane,
            section_key: section_key.into(),
        }
    }

    /// Settings ▸ AI ▸ On device ▸ Media search encoder.
    pub fn media_search_encoder() -> Self {
        Self::new(
            PreferencesPane::AiOnDevice,
            "settings.ai.section_header.media_search_encoder",
        )
    }

    /// Parses `Pane` or `Pane#section.key`. The pane uses the name saved in
    /// the dialog state (older aliases included). Returns `None` for an
    /// unknown pane or a section key that is not in the translation catalog,
    /// so a typo fails loudly at the call site instead of silently landing
    /// at the top of the pane.
    pub fn parse(id: &str) -> Option<Self> {
        let (pane, section) = match id.split_once(Self::SEPARATOR) {
            Some((pane, section)) => (pane.trim(), section.trim()),
            None => (id.trim(), ""),
        };
        if pane.is_empty() {
            return None;
        }
        let pane: PreferencesPane =
            serde_json::from_value(serde_json::Value::String(pane.to_string())).ok()?;
        if !section.is_empty() && !sqlly_i18n::contains_key(section) {
            return None;
        }
        Some(Self::new(pane, section))
    }

    /// The string form [`Self::parse`] reads back.
    pub fn id(&self) -> String {
        let pane = serde_json::to_value(&self.pane)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        if self.section_key.is_empty() {
            pane
        } else {
            format!("{pane}{}{}", Self::SEPARATOR, self.section_key)
        }
    }

    /// The header text this anchor matches in the active language, or
    /// `None` for a pane-top anchor.
    pub fn section_title(&self) -> Option<String> {
        if self.section_key.is_empty() {
            None
        } else {
            Some(crate::localization::text(&self.section_key))
        }
    }
}

/// The section the pane should scroll to, shared with the marker that does
/// the scrolling (it runs in paint, outside any `&mut self`).
#[derive(Debug)]
pub(super) struct PendingAnchor {
    pub title: String,
    pub frames_left: u8,
}

pub(super) type PendingAnchorSlot = Rc<RefCell<Option<PendingAnchor>>>;

/// Whether a header with text `title` is the pending anchor target.
pub(super) fn anchor_matches(slot: &PendingAnchorSlot, title: &str) -> bool {
    slot.borrow().as_ref().is_some_and(|p| p.title == title)
}

/// The scroll offset that puts an element at `element_y` (window space) a
/// `margin` below the top of a viewport starting at `viewport_y`, given the
/// current offset. Offsets are zero or negative, as gpui stores them.
pub(super) fn top_align_offset(
    current: Pixels,
    element_y: Pixels,
    viewport_y: Pixels,
    margin: Pixels,
) -> Pixels {
    let y = element_y - viewport_y;
    (current - (y - margin)).min(px(0.))
}

impl PreferencesWindow {
    /// Select `anchor`'s pane and scroll its section to the top, briefly
    /// highlighting the section header.
    pub fn reveal_anchor(&mut self, anchor: &SettingsAnchor, cx: &mut Context<Self>) {
        self.select_pane(anchor.pane.clone(), cx);
        let Some(title) = anchor.section_title() else {
            return;
        };
        *self.pending_anchor.borrow_mut() = Some(PendingAnchor {
            title: title.clone(),
            frames_left: ALIGN_FRAMES,
        });
        self.anchor_highlight = Some(title.clone());
        self.anchor_runway = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HIGHLIGHT_FOR).await;
            let _ = this.update(cx, |view, cx| {
                if view.anchor_highlight.as_deref() == Some(title.as_str()) {
                    view.anchor_highlight = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Whether the section header `title` is the one just jumped to.
    pub(super) fn anchor_highlighted(&self, title: &str) -> bool {
        self.anchor_highlight.as_deref() == Some(title)
    }

    /// A zero-size marker on the anchored header that scrolls the pane until
    /// the header sits at the top, then clears the pending anchor.
    pub(super) fn anchor_marker(&self) -> AnyElement {
        let scroll = self.pane_scroll.clone();
        let slot = self.pending_anchor.clone();
        div()
            .absolute()
            .top_0()
            .left_0()
            .w_0()
            .h_0()
            .child(canvas(
                move |bounds: Bounds<Pixels>, window, _app| {
                    let mut pending = slot.borrow_mut();
                    let Some(state) = pending.as_mut() else {
                        return;
                    };
                    let viewport = scroll.bounds();
                    if viewport.size.height > px(0.) {
                        let current = scroll.offset();
                        let target = top_align_offset(
                            current.y,
                            bounds.origin.y,
                            viewport.origin.y,
                            px(Theme::scaled(4.)),
                        );
                        if (target - current.y).abs() > px(0.5) {
                            scroll.set_offset(point(current.x, target));
                        }
                    }
                    state.frames_left = state.frames_left.saturating_sub(1);
                    if state.frames_left == 0 {
                        *pending = None;
                    }
                    window.refresh();
                },
                |_, _, _, _| {},
            ))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pane_and_section() {
        let anchor =
            SettingsAnchor::parse("AiOnDevice#settings.ai.section_header.media_search_encoder")
                .expect("known pane and section");
        assert_eq!(anchor, SettingsAnchor::media_search_encoder());
    }

    #[test]
    fn bare_pane_anchors_the_top() {
        let anchor = SettingsAnchor::parse("AiMcp").expect("known pane");
        assert_eq!(anchor.pane, PreferencesPane::AiMcp);
        assert!(anchor.section_key.is_empty());
        assert_eq!(anchor.section_title(), None);
    }

    #[test]
    fn pane_aliases_resolve() {
        let anchor = SettingsAnchor::parse("SqlFormatting").expect("alias");
        assert_eq!(anchor.pane, PreferencesPane::EditorFormatting);
    }

    #[test]
    fn rejects_unknown_pane_or_section() {
        assert_eq!(SettingsAnchor::parse(""), None);
        assert_eq!(
            SettingsAnchor::parse("#settings.ai.section_header.agent_mode"),
            None
        );
        assert_eq!(SettingsAnchor::parse("NoSuchPane"), None);
        assert_eq!(
            SettingsAnchor::parse("AiOnDevice#settings.ai.section_header.nope"),
            None
        );
    }

    #[test]
    fn id_round_trips() {
        for anchor in [
            SettingsAnchor::media_search_encoder(),
            SettingsAnchor::new(PreferencesPane::Themes, ""),
        ] {
            assert_eq!(SettingsAnchor::parse(&anchor.id()), Some(anchor));
        }
    }

    #[test]
    fn media_encoder_anchor_points_at_its_header_text() {
        let title = SettingsAnchor::media_search_encoder()
            .section_title()
            .expect("section anchor");
        assert_eq!(
            title,
            crate::localization::text("settings.ai.section_header.media_search_encoder")
        );
        let slot: PendingAnchorSlot = Rc::new(RefCell::new(Some(PendingAnchor {
            title: title.clone(),
            frames_left: 1,
        })));
        assert!(anchor_matches(&slot, &title));
        assert!(!anchor_matches(
            &slot,
            &crate::localization::text("settings.ai.section_header.agent_mode")
        ));
    }

    #[test]
    fn top_align_moves_header_to_viewport_top() {
        // Header 600px into a viewport that starts at y=100, not yet scrolled.
        let offset = top_align_offset(px(0.), px(700.), px(100.), px(4.));
        assert_eq!(offset, px(-596.));
        // Already aligned: no change.
        let offset = top_align_offset(px(-596.), px(104.), px(100.), px(4.));
        assert_eq!(offset, px(-596.));
        // Header above the viewport scrolls back, never past the top.
        let offset = top_align_offset(px(-10.), px(80.), px(100.), px(4.));
        assert_eq!(offset, px(0.));
    }
}
