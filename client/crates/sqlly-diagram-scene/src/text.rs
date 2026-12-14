//! Text measurement for card sizing (Spec §9: "Use a shared text measurement
//! interface; GPUI and browser can differ in font metrics but persistent card
//! dimensions and anchor policy are stable").
//!
//! Card sizes come from [`TextMeasurer::measure`] plus the layout's
//! `sizes` overrides. A layout override always wins, so a persisted card keeps
//! its dimensions whatever the host's fonts measure; only cards without an
//! override are content-sized, and only those change width when a host swaps
//! in a different measurer.

/// Renderer-supplied text metrics.
///
/// Implementations must be deterministic for a given `(text, font_size)` and
/// must not touch the document: the scene calls this while hashing card
/// content, and a wobbling measurement would thrash every cache downstream.
pub trait TextMeasurer {
    /// The advance width, in logical pixels at 1:1 zoom, of `text` set at
    /// `font_size`. Returns `0.0` for a non-finite or non-positive size.
    fn measure(&self, text: &str, font_size: f64) -> f64;
}

/// Deterministic fallback measurer: fixed per-character advance classes in
/// em units, no fonts, no platform, no shaping. Every platform and WASM build
/// measures identically, so tests and golden scenes stay reproducible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FallbackMeasurer;

/// The shared fallback measurer — the default for every
/// [`crate::scene::SceneCache`] until the host installs its own through
/// [`crate::scene::SceneCache::set_measurer`].
pub static FALLBACK_MEASURER: FallbackMeasurer = FallbackMeasurer;

/// Precomputed advance widths in em units for ASCII bytes `0..128`.
const ASCII_WIDTH: [f64; 128] = ascii_width_table();

const fn ascii_width_table() -> [f64; 128] {
    let mut table = [0.56; 128];
    let mut i = 0usize;
    while i < 128 {
        table[i] = match i as u8 {
            b'\t' => 1.2,
            b'\n' | b'\r' => 0.0,
            b' ' => 0.28,
            b'i' | b'l' | b'j' | b't' | b'f' | b'r' | b'I' | b'.' | b',' | b':' | b';' | b'\''
            | b'"' | b'|' | b'!' | b'`' => 0.32,
            b'm' | b'w' | b'M' | b'W' | b'@' | b'%' => 0.92,
            b'A'..=b'Z' | b'0'..=b'9' => 0.66,
            _ => 0.56,
        };
        i += 1;
    }
    table
}

impl TextMeasurer for FallbackMeasurer {
    fn measure(&self, text: &str, font_size: f64) -> f64 {
        if !font_size.is_finite() || font_size <= 0.0 {
            return 0.0;
        }
        let ems: f64 = if text.is_ascii() {
            let mut sum = 0.0f64;
            for &b in text.as_bytes() {
                sum += ASCII_WIDTH[b as usize];
            }
            sum
        } else {
            text.chars().map(char_width_em).sum()
        };
        if !ems.is_finite() {
            return 0.0;
        }
        ems * font_size
    }
}

/// The fallback advance of one character, in em units. Roughly a sans-serif
/// Latin face: narrow ascenders and punctuation, wide round capitals, full-width
/// CJK, and a small tab stop.
fn char_width_em(c: char) -> f64 {
    match c {
        '\t' => 1.2,
        '\n' | '\r' => 0.0,
        ' ' => 0.28,
        'i' | 'l' | 'j' | 't' | 'f' | 'r' | 'I' | '.' | ',' | ':' | ';' | '\'' | '"' | '|'
        | '!' | '`' => 0.32,
        'm' | 'w' | 'M' | 'W' | '@' | '%' => 0.92,
        c if is_full_width(c) => 1.0,
        c if c.is_uppercase() || c.is_ascii_digit() => 0.66,
        _ => 0.56,
    }
}

/// True for the CJK, Hangul and full-width ranges that occupy a whole em.
fn is_full_width(c: char) -> bool {
    matches!(
        u32::from(c),
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFD
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_is_deterministic_and_monotonic_in_size() {
        let a = FALLBACK_MEASURER.measure("user_id", 12.0);
        let b = FALLBACK_MEASURER.measure("user_id", 12.0);
        assert_eq!(a, b);
        assert!(a > 0.0);
        assert_eq!(FALLBACK_MEASURER.measure("user_id", 24.0), a * 2.0);
        assert_eq!(FALLBACK_MEASURER.measure("", 12.0), 0.0);
    }

    #[test]
    fn fallback_rejects_unusable_font_sizes() {
        assert_eq!(FALLBACK_MEASURER.measure("abc", 0.0), 0.0);
        assert_eq!(FALLBACK_MEASURER.measure("abc", -3.0), 0.0);
        assert_eq!(FALLBACK_MEASURER.measure("abc", f64::NAN), 0.0);
    }

    #[test]
    fn wider_glyphs_measure_wider() {
        let narrow = FALLBACK_MEASURER.measure("iii", 10.0);
        let wide = FALLBACK_MEASURER.measure("mmm", 10.0);
        let cjk = FALLBACK_MEASURER.measure("日本語", 10.0);
        assert!(narrow < wide);
        assert!(wide < cjk);
    }

    #[test]
    fn ascii_table_matches_char_width_em_bit_for_bit() {
        for b in 0u8..128u8 {
            assert_eq!(
                ASCII_WIDTH[b as usize].to_bits(),
                char_width_em(b as char).to_bits(),
                "mismatch for ASCII byte {b}"
            );
        }
        let sample = "user_accounts_2026: VARCHAR(255) | %@!'\t\n";
        let expected: f64 = sample.chars().map(char_width_em).sum::<f64>() * 12.0;
        assert_eq!(
            FALLBACK_MEASURER.measure(sample, 12.0).to_bits(),
            expected.to_bits()
        );
    }
}
