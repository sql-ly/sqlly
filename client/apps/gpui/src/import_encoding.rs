//! Decode import file bytes to UTF-8 text with a visible encoding label.

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::Encoding;

/// At most this many bytes are fed to the charset detector (speed).
pub const DETECTOR_BYTE_CAP: usize = 1024 * 1024;

pub struct DecodedText {
    pub text: String,
    pub encoding_label: &'static str,
    pub had_bom: bool,
    pub lossy: bool,
}

/// BOM first (UTF-8, UTF-16 LE/BE via [`Encoding::for_bom`]), else chardetng
/// guess, else UTF-8. Always returns text; [`DecodedText::lossy`] is true when
/// replacement characters were emitted.
pub fn decode_import_bytes(bytes: &[u8]) -> DecodedText {
    if let Some((encoding, bom_len)) = Encoding::for_bom(bytes) {
        let (decoded, lossy) = encoding.decode_without_bom_handling(&bytes[bom_len..]);
        return DecodedText {
            text: decoded.into_owned(),
            encoding_label: encoding.name(),
            had_bom: true,
            lossy,
        };
    }

    // A file that is valid UTF-8 end to end is UTF-8; no guess can beat
    // that, and the check is far cheaper than a wrong guess.
    if let Ok(text) = std::str::from_utf8(bytes) {
        return DecodedText {
            text: text.to_owned(),
            encoding_label: encoding_rs::UTF_8.name(),
            had_bom: false,
            lossy: false,
        };
    }

    // Only the first `DETECTOR_BYTE_CAP` bytes are sampled. When the sample
    // is cut short it must not be fed as the end of input: a multibyte
    // character straddling the cut would look like a broken UTF-8 tail and
    // tip the guess to a legacy encoding (mojibake for the whole file).
    let detect_len = bytes.len().min(DETECTOR_BYTE_CAP);
    let whole_file = detect_len == bytes.len();
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(&bytes[..detect_len], whole_file);
    let encoding = detector.guess(None, Utf8Detection::Allow);
    let (decoded, lossy) = encoding.decode_without_bom_handling(bytes);
    DecodedText {
        text: decoded.into_owned(),
        encoding_label: encoding.name(),
        had_bom: false,
        lossy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_utf8_is_stripped_and_flagged() {
        let bytes = b"\xEF\xBB\xBFid,name\n1,Ada";
        let decoded = decode_import_bytes(bytes);
        assert!(decoded.had_bom);
        assert_eq!(decoded.encoding_label, "UTF-8");
        assert_eq!(decoded.text, "id,name\n1,Ada");
        assert!(!decoded.lossy);
    }

    #[test]
    fn utf16le_bom_decodes_to_expected_text() {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend_from_slice(&[0x48, 0x00, 0x69, 0x00]); // "Hi"
        let decoded = decode_import_bytes(&bytes);
        assert!(decoded.had_bom);
        assert_eq!(decoded.text, "Hi");
        assert!(!decoded.lossy);
    }

    #[test]
    fn gbk_bytes_decode_with_gbk_label() {
        // "名称" in GBK
        let bytes = [0xC3, 0xFB, 0xB3, 0xC6];
        let decoded = decode_import_bytes(&bytes);
        assert_eq!(decoded.encoding_label, "GBK");
        assert_eq!(decoded.text, "名称");
        assert!(!decoded.lossy);
    }

    #[test]
    fn plain_ascii_is_utf8_without_loss() {
        let decoded = decode_import_bytes(b"id\n1");
        assert!(!decoded.had_bom);
        assert_eq!(decoded.encoding_label, "UTF-8");
        assert_eq!(decoded.text, "id\n1");
        assert!(!decoded.lossy);
    }

    #[test]
    fn truncated_multibyte_tail_is_lossy() {
        let bytes = b"\xEF\xBB\xBF\xe4\xb8".to_vec();
        let decoded = decode_import_bytes(&bytes);
        assert!(decoded.lossy);
        assert!(decoded.text.contains('\u{FFFD}'));
    }

    // https://github.com/phpmyadmin/phpmyadmin/issues/20590 — phpMyAdmin read
    // CSV in 32 KiB byte chunks and corrupted the multibyte character that
    // straddled each boundary. A large file must decode with no corruption.
    #[test]
    fn multibyte_text_survives_every_32k_boundary() {
        let mut csv = String::from("id,name\n");
        let mut row = 0usize;
        while csv.len() < 256 * 1024 {
            csv.push_str(&format!("{row},日本語のテキスト🙂é\n"));
            row += 1;
        }
        assert!((1..csv.len() / 32768).any(|k| !csv.is_char_boundary(k * 32768)));
        let decoded = decode_import_bytes(csv.as_bytes());
        assert!(!decoded.lossy);
        assert_eq!(decoded.encoding_label, "UTF-8");
        assert!(decoded.text == csv, "decoded text differs from the file");
    }

    /// A UTF-8 CSV longer than the detector cap, shifted so a multibyte
    /// character straddles `DETECTOR_BYTE_CAP`.
    fn csv_straddling_the_detector_cap() -> String {
        let mut csv = String::from("id,name\n");
        let mut row = 0usize;
        while csv.len() < DETECTOR_BYTE_CAP + 64 * 1024 {
            csv.push_str(&format!("{row},日本語のテキスト🙂é\n"));
            row += 1;
        }
        while csv.is_char_boundary(DETECTOR_BYTE_CAP) {
            csv.insert(0, '#');
        }
        csv
    }

    // Same failure class at the charset detector's 1 MiB sampling cap
    // (phpmyadmin #20590): when a multibyte character straddled the cap, the
    // cut sample ended in a partial UTF-8 sequence, the detector guessed
    // windows-1252, and the whole UTF-8 file decoded as mojibake without
    // being flagged lossy.
    #[test]
    fn multibyte_text_survives_the_detector_cap_boundary() {
        let csv = csv_straddling_the_detector_cap();
        // The text really does put multibyte characters across 32 KiB marks.
        assert!((1..csv.len() / 32768).any(|k| !csv.is_char_boundary(k * 32768)));
        let decoded = decode_import_bytes(csv.as_bytes());
        assert!(!decoded.lossy);
        assert_eq!(decoded.encoding_label, "UTF-8");
        assert!(decoded.text == csv, "decoded text differs from the file");
    }

    // One bad byte past the cap must not flip a UTF-8 file to a legacy
    // encoding either: the sample is clean UTF-8, so the file decodes as
    // UTF-8 and only the bad byte is replaced (and flagged lossy).
    #[test]
    fn utf8_file_with_a_bad_byte_after_the_cap_stays_utf8() {
        let csv = csv_straddling_the_detector_cap();
        let mut bytes = csv.clone().into_bytes();
        bytes.push(0xFF);
        let decoded = decode_import_bytes(&bytes);
        assert_eq!(decoded.encoding_label, "UTF-8");
        assert!(decoded.lossy);
        assert!(decoded.text == format!("{csv}\u{FFFD}"));
    }
}
