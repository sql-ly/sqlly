//! Style by label (feature 13): palette slots and icons from
//! `sqlly_intel::graph::view::style` turned into theme colors and app icons,
//! and the user's per-label choices loaded from and saved to app storage.
//!
//! Slot colors derive from the theme's accent by golden-ratio hue rotation
//! (the same rule the result chart uses for its series), so they follow the
//! active theme in light and dark. A grayscale accent falls back to a fixed
//! hue ladder at the accent's lightness.

use gpui::Hsla;
use sqlly_intel::graph::view::StyleRules;
use sqlly_intel::graph::view::style::{NodeIcon, PALETTE_LEN};

use crate::host_storage::StorageArea;
use crate::icon_catalog::AppIcon;
use crate::theme::Theme;

const STYLE_FILE: &str = "graph-styles.json";
const HUE_STEP: f32 = 0.618_034;

/// Theme color for a palette slot; `None` (unlabeled) is the dim text color.
pub fn slot_color(slot: Option<u8>) -> Hsla {
    let Some(slot) = slot else {
        return Theme::text_dim();
    };
    let accent = Theme::accent();
    let dark = Theme::bg().l < 0.5;
    slot_color_for(accent, dark, slot)
}

fn slot_color_for(accent: Hsla, dark: bool, slot: u8) -> Hsla {
    let slot = slot % PALETTE_LEN;
    let base_hue = if accent.s >= 0.08 { accent.h } else { 0.58 };
    let h = (base_hue + HUE_STEP * f32::from(slot)).fract();
    // Alternate lightness a little so neighbouring hues stay apart.
    let shade = if slot.is_multiple_of(2) { 0.0 } else { 0.06 };
    Hsla {
        h,
        s: if accent.s >= 0.08 {
            accent.s.clamp(0.5, 0.8)
        } else {
            0.55
        },
        l: if dark { 0.62 + shade } else { 0.46 - shade },
        a: 1.0,
    }
}

/// Readable text on top of a slot color.
pub fn on_slot_color(fill: Hsla) -> Hsla {
    if fill.l > 0.55 {
        gpui::black()
    } else {
        gpui::white()
    }
}

pub fn icon_asset(icon: NodeIcon) -> Option<AppIcon> {
    Some(match icon {
        NodeIcon::Circle => return None,
        NodeIcon::Person => AppIcon::AccountUser,
        NodeIcon::Company => AppIcon::Organization,
        NodeIcon::Place => AppIcon::Globe,
        NodeIcon::Product => AppIcon::Inbox,
        NodeIcon::Document => AppIcon::View,
        NodeIcon::Tag => AppIcon::Index,
        NodeIcon::Event => AppIcon::Event,
        NodeIcon::Account => AppIcon::Security,
        NodeIcon::Database => AppIcon::Database,
    })
}

/// Menu text for an icon choice.
pub fn icon_label(icon: NodeIcon) -> String {
    crate::localization::text(match icon {
        NodeIcon::Circle => "graph.result_view.style.icon_circle",
        NodeIcon::Person => "graph.result_view.style.icon_person",
        NodeIcon::Company => "graph.result_view.style.icon_company",
        NodeIcon::Place => "graph.result_view.style.icon_place",
        NodeIcon::Product => "graph.result_view.style.icon_product",
        NodeIcon::Document => "graph.result_view.style.icon_document",
        NodeIcon::Tag => "graph.result_view.style.icon_tag",
        NodeIcon::Event => "graph.result_view.style.icon_event",
        NodeIcon::Account => "graph.result_view.style.icon_account",
        NodeIcon::Database => "graph.result_view.style.icon_database",
    })
}

/// The saved per-label styles (empty when none were saved or the file is
/// unreadable).
pub fn load_rules() -> StyleRules {
    crate::host_storage::load_text(StorageArea::Config, STYLE_FILE)
        .map(|t| StyleRules::from_json(&t))
        .unwrap_or_default()
}

pub fn save_rules(rules: &StyleRules) {
    if let Err(e) =
        crate::host_storage::store_text(StorageArea::Config, STYLE_FILE, &rules.to_json())
    {
        tracing::warn!("graph styles not saved: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_distinct_in_both_modes() {
        for accent in [
            gpui::hsla(0.6, 0.7, 0.5, 1.0),
            gpui::hsla(0.0, 0.0, 0.5, 1.0),
        ] {
            for dark in [false, true] {
                let colors: Vec<Hsla> = (0..PALETTE_LEN)
                    .map(|s| slot_color_for(accent, dark, s))
                    .collect();
                for i in 0..colors.len() {
                    for j in i + 1..colors.len() {
                        let dh = (colors[i].h - colors[j].h).abs();
                        let dh = dh.min(1.0 - dh);
                        let dl = (colors[i].l - colors[j].l).abs();
                        assert!(dh > 0.02 || dl > 0.04, "slots {i} and {j} look alike");
                    }
                }
                assert_eq!(
                    slot_color_for(accent, dark, 3),
                    slot_color_for(accent, dark, 13)
                );
            }
        }
    }

    #[test]
    fn every_icon_has_a_label_and_most_have_art() {
        for icon in NodeIcon::ALL {
            assert!(!icon_label(icon).is_empty());
        }
        assert!(icon_asset(NodeIcon::Circle).is_none());
        assert!(icon_asset(NodeIcon::Person).is_some());
    }

    #[test]
    fn rules_persist_through_host_storage() {
        let dir = std::env::temp_dir().join(format!("sqlly-graph-style-{}", std::process::id()));
        let _guard = crate::host_storage::test_support::redirect_storage(dir.clone());
        assert_eq!(load_rules(), StyleRules::default());
        let mut rules = StyleRules::default();
        rules.update_label("Person", |s| s.color = Some(3));
        save_rules(&rules);
        assert_eq!(load_rules(), rules);
        let _ = std::fs::remove_dir_all(dir);
    }
}
