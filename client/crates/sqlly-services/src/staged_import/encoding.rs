//! Which text encoding a file uses, from a sample of it.

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use sqlly_core::DisplayMessage;

use super::say;

/// What the encoding menu offers. Any label `encoding_rs` knows also works.
pub const CHOICES: [&str; 12] = [
    "UTF-8",
    "UTF-16LE",
    "UTF-16BE",
    "windows-1252",
    "ISO-8859-2",
    "windows-1251",
    "GBK",
    "gb18030",
    "Big5",
    "Shift_JIS",
    "EUC-KR",
    "macintosh",
];

/// How a line that is not in the file's own encoding is shown.
pub fn fallback() -> &'static Encoding {
    WINDOWS_1252
}

pub struct Detected {
    pub encoding: &'static Encoding,
    /// Bytes to skip at the start.
    pub bom: usize,
    pub evidence: DisplayMessage,
}

pub fn by_name(name: &str) -> Option<&'static Encoding> {
    Encoding::for_label(name.trim().as_bytes())
}

/// The length of a byte order mark for `encoding` at the start of `sample`.
pub fn bom_length(sample: &[u8], encoding: &'static Encoding) -> usize {
    match Encoding::for_bom(sample) {
        Some((found, length)) if found == encoding => length,
        _ => 0,
    }
}

/// `whole` is true when `sample` is the entire file.
pub fn detect(sample: &[u8], whole: bool) -> Detected {
    if let Some((encoding, bom)) = Encoding::for_bom(sample) {
        return Detected {
            encoding,
            bom,
            evidence: say(
                "workbench.staged_import.evidence.encoding_mark",
                "{encoding}: the file starts with its byte order mark.",
                &[("encoding", &encoding.name())],
            ),
        };
    }
    if let Some(encoding) = utf16_without_mark(sample) {
        return Detected {
            encoding,
            bom: 0,
            evidence: say(
                "workbench.staged_import.evidence.encoding_zero_bytes",
                "{encoding}: every second byte is zero.",
                &[("encoding", &encoding.name())],
            ),
        };
    }
    // A whole sample line by line: one bad line must not turn a UTF-8 file
    // into another encoding, and it is reported on its own row instead.
    let (mut good, mut bad) = (0u64, 0u64);
    let last = sample.split(|b| *b == b'\n').count();
    for (i, line) in sample.split(|b| *b == b'\n').enumerate() {
        match std::str::from_utf8(line) {
            Ok(_) if line.is_ascii() => {}
            Ok(_) => good += 1,
            // The sample may stop inside a character.
            Err(e) if i + 1 == last && !whole && e.error_len().is_none() => {}
            Err(_) => bad += 1,
        }
    }
    if bad == 0 {
        let evidence = if good == 0 {
            say(
                "workbench.staged_import.evidence.encoding_ascii",
                "UTF-8: the part checked holds only plain ASCII. Rows that turn out not to be UTF-8 are set aside.",
                &[],
            )
        } else {
            say(
                "workbench.staged_import.evidence.encoding_utf8",
                "UTF-8: {count} lines with special characters are all valid.",
                &[("count", &good)],
            )
        };
        return Detected {
            encoding: UTF_8,
            bom: 0,
            evidence,
        };
    }
    if good > bad {
        return Detected {
            encoding: UTF_8,
            bom: 0,
            evidence: say(
                "workbench.staged_import.evidence.encoding_mixed",
                "UTF-8, mixed with something else: {good} lines are valid and {bad} are not. The others are set aside for you to check.",
                &[("good", &good), ("bad", &bad)],
            ),
        };
    }
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(sample, whole);
    let encoding = detector.guess(None, Utf8Detection::Deny);
    Detected {
        encoding,
        bom: 0,
        evidence: say(
            "workbench.staged_import.evidence.encoding_guess",
            "{encoding}: a guess from the letters used, because {bad} lines are not UTF-8. Check the accents below.",
            &[("encoding", &encoding.name()), ("bad", &bad)],
        ),
    }
}

/// UTF-16 text in a Latin script has a zero in almost every pair of bytes,
/// always on the same side. No other text encoding holds zeros.
fn utf16_without_mark(sample: &[u8]) -> Option<&'static Encoding> {
    let pairs = sample.len() / 2;
    if pairs < 4 {
        return None;
    }
    let zero = |side: usize| {
        sample
            .iter()
            .skip(side)
            .step_by(2)
            .filter(|b| **b == 0)
            .count()
    };
    let (even, odd) = (zero(0), zero(1));
    if odd * 2 > pairs && even * 20 < pairs {
        Some(UTF_16LE)
    } else if even * 2 > pairs && odd * 20 < pairs {
        Some(UTF_16BE)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_latin_line_does_not_change_a_utf8_file() {
        let mut bytes = "né\nçà\nüb\n".as_bytes().to_vec();
        bytes.extend_from_slice(b"caf\xe9\n");
        assert_eq!(detect(&bytes, true).encoding, UTF_8);
    }

    #[test]
    fn a_sample_cut_inside_a_character_is_still_utf8() {
        let bytes = "naïve\ncafé".as_bytes();
        let cut = &bytes[..bytes.len() - 1];
        assert_eq!(detect(cut, false).encoding, UTF_8);
        let only = &"é".as_bytes()[..1];
        assert_eq!(detect(only, false).encoding, UTF_8);
        assert_ne!(detect(only, true).encoding, UTF_8);
    }

    #[test]
    fn utf16_is_found_with_and_without_its_mark() {
        let le: Vec<u8> = "id,name\n1,Ada\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(detect(&le, true).encoding, UTF_16LE);
        let mut marked = vec![0xFE, 0xFF];
        marked.extend("id".encode_utf16().flat_map(u16::to_be_bytes));
        let found = detect(&marked, true);
        assert_eq!(found.encoding, UTF_16BE);
        assert_eq!(found.bom, 2);
    }

    #[test]
    fn every_offered_encoding_exists() {
        for name in CHOICES {
            assert_eq!(by_name(name).map(Encoding::name), Some(name));
        }
    }
}
