//! Raster brand artwork (PNG logos) that the UI draws as images rather than
//! themeable glyphs. Every monochrome, themeable icon now lives in the
//! generated [`crate::icon_catalog`] (see `assets/icons/manifest.toml`); this
//! module is only the full-colour logos the titlebar and dialogs embed.

use std::sync::{Arc, OnceLock};

use gpui::{RenderImage, Styled, px};
use gpui_component::Icon;

use crate::icon_catalog::AppIcon;
use crate::theme::Theme;

/// Hugeicons disclosure chevron: down when expanded, right when collapsed.
pub fn disclosure_chevron(expanded: bool) -> Icon {
    Icon::empty()
        .path(if expanded {
            AppIcon::ChevronDown.path()
        } else {
            AppIcon::ChevronRight.path()
        })
        .size(px(Theme::scaled(10.0)))
}

/// Padlock, sized for a result name's header.
pub fn lock() -> Icon {
    Icon::empty()
        .path(AppIcon::Lock.path())
        .size(px(Theme::scaled(11.0)))
}

/// Down chevron for menus and selects.
pub fn chevron_down() -> Icon {
    Icon::empty()
        .path(AppIcon::ChevronDown.path())
        .size(px(Theme::toolbar_icon_size()))
}

const ENTRA_ID_PNG: &[u8] = include_bytes!("../resources/icons/entra-id@2x.png");
/// 32×32 pixel-art pig; drawn at 16pt so retina gets a true 2× mark.
const SQLLY_PNG: &[u8] = include_bytes!("../resources/icons/sqlly@2x.png");

fn load() -> Option<Arc<RenderImage>> {
    let dynamic = image::load_from_memory(ENTRA_ID_PNG).ok()?;
    let rgba = dynamic.to_rgba8();
    let frame = image::Frame::new(rgba);
    Some(Arc::new(RenderImage::new([frame])))
}

pub fn entra_id_icon() -> Option<Arc<RenderImage>> {
    static ICON: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
    ICON.get_or_init(load).clone()
}

/// The Entra mark as a single-ink silhouette (the artwork's alpha filled with
/// `ink`), for chrome such as the sign-in segments, where a full-colour brand
/// mark would be the loudest thing in the form. Cached per ink.
pub fn entra_id_icon_mono(ink: gpui::Hsla) -> Option<Arc<RenderImage>> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    type ByInk = Mutex<HashMap<[u8; 4], Option<Arc<RenderImage>>>>;
    static CACHE: OnceLock<ByInk> = OnceLock::new();
    let rgba = gpui::Rgba::from(ink);
    let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let key = [
        channel(rgba.r),
        channel(rgba.g),
        channel(rgba.b),
        channel(rgba.a),
    ];
    let mut cache = CACHE.get_or_init(Default::default).lock().ok()?;
    cache
        .entry(key)
        .or_insert_with(|| tinted_silhouette(ENTRA_ID_PNG, key))
        .clone()
}

/// `bytes`' alpha channel filled with one colour (`[r, g, b, a]`), stored BGRA
/// as GPUI's `RenderImage` expects.
fn tinted_silhouette(bytes: &[u8], [r, g, b, a]: [u8; 4]) -> Option<Arc<RenderImage>> {
    let mut rgba = image::load_from_memory(bytes).ok()?.to_rgba8();
    for px in rgba.pixels_mut() {
        let alpha = (u16::from(px.0[3]) * u16::from(a) / 255) as u8;
        px.0 = [b, g, r, alpha];
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(rgba)])))
}

fn load_brand_png(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let dynamic = image::load_from_memory(bytes).ok()?;
    // GPUI's RenderImage samples the buffer as BGRA — swap the red/blue
    // channels so the artwork keeps its true colors.
    let mut rgba = dynamic.to_rgba8();
    for px in rgba.pixels_mut() {
        px.0.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Some(Arc::new(RenderImage::new([frame])))
}

/// The 16pt title-bar pig (32px source).
pub fn sqlly_icon() -> Option<Arc<RenderImage>> {
    static ICON: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
    ICON.get_or_init(|| load_brand_png(SQLLY_PNG)).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entra_id_png_loads() {
        let icon = entra_id_icon();
        assert!(icon.is_some(), "Entra ID PNG should decode successfully");
    }

    #[test]
    fn entra_id_png_is_cached() {
        let a = entra_id_icon();
        let b = entra_id_icon();
        assert!(
            a.as_ref()
                .map(|a| Arc::ptr_eq(a, b.as_ref().unwrap()))
                .unwrap_or(false),
            "entra_id_icon should return the same Arc on repeated calls"
        );
    }

    #[test]
    fn sqlly_titlebar_png_is_32px() {
        let img = image::load_from_memory(SQLLY_PNG).expect("title-bar PNG should decode");
        assert_eq!(img.width(), 32, "title-bar mark is 32px (@2x for 16pt)");
        assert_eq!(img.height(), 32);
        assert!(
            sqlly_icon().is_some(),
            "title-bar pig should decode as a GPU image"
        );
    }

    #[test]
    fn sqlly_icon_is_cached() {
        let a = sqlly_icon();
        let b = sqlly_icon();
        assert!(
            a.as_ref()
                .map(|a| Arc::ptr_eq(a, b.as_ref().unwrap()))
                .unwrap_or(false),
            "sqlly_icon should return the same Arc on repeated calls"
        );
    }
}

#[cfg(test)]
mod mono_tests {
    use super::*;

    #[test]
    fn the_mono_entra_mark_is_one_ink_with_the_artworks_shape() {
        let image = tinted_silhouette(ENTRA_ID_PNG, [10, 20, 30, 255]).expect("decodes");
        let bytes = image.as_bytes(0).expect("one frame");
        let original = image::load_from_memory(ENTRA_ID_PNG).unwrap().to_rgba8();
        assert_eq!(bytes.len(), original.as_raw().len());
        let mut opaque = 0;
        for (tinted, source) in bytes.as_chunks::<4>().0.iter().zip(original.pixels()) {
            // Stored BGRA: blue, green, red, alpha.
            assert_eq!(&tinted[..3], &[30, 20, 10]);
            assert_eq!(tinted[3], source.0[3]);
            opaque += usize::from(source.0[3] > 0);
        }
        assert!(opaque > 0, "the mark has a shape");
    }
}
