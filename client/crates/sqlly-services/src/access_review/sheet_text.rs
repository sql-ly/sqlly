//! What a spreadsheet program does to a CSV file between opening and saving it: another encoding
//! and separator, and cells that look like numbers, dates or TRUE rewritten as such.

/// The text of a saved sheet, and whether its encoding may have lost characters.
pub(super) struct SheetText {
    pub text: String,
    /// The file is in a regional code page, so letters outside ASCII cannot be trusted.
    pub lossy: bool,
}

/// Fails only for files that are not text at all, with what to do instead.
pub(super) fn decode(bytes: &[u8]) -> Result<SheetText, String> {
    let exact = |text: String| Ok(SheetText { text, lossy: false });
    if bytes.starts_with(b"PK") || bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        return Err(
            "this is an Excel workbook; in Excel choose Save As, pick \"CSV UTF-8 (Comma delimited)\", and import that file"
                .to_string(),
        );
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return exact(String::from_utf8_lossy(rest).into_owned());
    }
    for (bom, little) in [([0xFF, 0xFE], true), ([0xFE, 0xFF], false)] {
        if let Some(rest) = bytes.strip_prefix(&bom) {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    if little {
                        u16::from_le_bytes(*pair)
                    } else {
                        u16::from_be_bytes(*pair)
                    }
                })
                .collect();
            return exact(String::from_utf16_lossy(&units));
        }
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => exact(text.to_string()),
        Err(_) => Ok(SheetText {
            text: bytes.iter().map(|b| windows_1252(*b)).collect(),
            lossy: true,
        }),
    }
}

fn windows_1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    match byte {
        0x80..=0x9F => HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

/// The separator of the header row, and the text without a leading `sep=` line.
pub(super) fn separator(text: &str) -> (u8, &str) {
    let first = text.lines().next().unwrap_or("");
    if let Some(mark) = first.trim().trim_matches('"').strip_prefix("sep=")
        && let Some(byte) = mark.bytes().next()
        && byte.is_ascii()
    {
        let rest = text[first.len()..].trim_start_matches(['\r', '\n']);
        return (byte, rest);
    }
    let count = |c: char| first.matches(c).count();
    let best = [',', ';', '\t']
        .into_iter()
        .max_by_key(|c| (count(*c), *c == ','))
        .unwrap_or(',');
    (best as u8, text)
}

/// Whether `cell` can be what a spreadsheet made of `original`.
pub(super) fn same_after_spreadsheet(original: &str, cell: &str, lossy: bool) -> bool {
    let (original, cell) = (one_line(original), one_line(cell));
    original == cell
        || same_number(&original, &cell)
        || same_truth(&original, &cell)
        || same_date(&original, &cell)
        || lossy && same_letters(&original, &cell)
}

/// Spreadsheets change line ends and trim cells; neither makes it another account.
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A number as typed, and how many digits of it are given.
fn number(text: &str) -> Option<(f64, i32)> {
    let text = text.replace(',', ".");
    let mantissa = text.split(['e', 'E']).next()?;
    let digits = mantissa.chars().filter(char::is_ascii_digit).count();
    let numeric = text
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'));
    if digits == 0 || !numeric {
        return None;
    }
    let value: f64 = text.parse().ok()?;
    value.is_finite().then_some((value, digits as i32))
}

fn same_number(original: &str, cell: &str) -> bool {
    let (Some((a, _)), Some((b, digits))) = (number(original), number(cell)) else {
        return false;
    };
    if a == b {
        return true;
    }
    // `1.23457E+15` is rounded to the digits shown; a number written out keeps fifteen and turns
    // the rest into zeros.
    let (kept, units) = if cell.contains(['e', 'E']) {
        (digits.min(15), 0.5)
    } else {
        (15, 1.0)
    };
    let last_place = 10f64.powi(a.abs().log10().floor() as i32 + 1 - kept);
    (a - b).abs() <= last_place * (units + 1e-6)
}

fn same_truth(original: &str, cell: &str) -> bool {
    const TRUE: [&str; 9] = [
        "true",
        "wahr",
        "vrai",
        "verdadero",
        "verdadeiro",
        "истина",
        "true()",
        "=true()",
        "=true",
    ];
    const FALSE: [&str; 9] = [
        "false", "falsch", "faux", "falso", "falso()", "ложь", "false()", "=false()", "=false",
    ];
    let (original, cell) = (original.to_lowercase(), cell.to_lowercase());
    [TRUE, FALSE]
        .iter()
        .any(|words| original == words[0] && words.contains(&cell.as_str()))
}

/// The numbers and month names of something a spreadsheet reads as a date. `None` when it is not
/// one. A word that is no English month is kept as an unknown month.
fn date_parts(text: &str) -> Option<Vec<Option<u32>>> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let of_kind = |x: char| {
            if c.is_ascii_digit() {
                x.is_ascii_digit()
            } else {
                c.is_alphabetic() && x.is_alphabetic()
            }
        };
        let end = rest.find(|x| !of_kind(x)).unwrap_or(rest.len());
        if end == 0 {
            if !matches!(c, '-' | '/' | '.' | ' ' | ',') {
                return None;
            }
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let word = &rest[..end];
        parts.push(if c.is_ascii_digit() {
            let n: u32 = word.parse().ok().filter(|n| *n <= 9999)?;
            // 2026 may come back as 26.
            Some(if n >= 1000 { n % 100 } else { n })
        } else {
            let word = word.to_lowercase();
            MONTHS
                .iter()
                .position(|m| word.starts_with(m) && word.len() <= 9)
                .map(|n| n as u32 + 1)
        });
        rest = &rest[end..];
    }
    (2..=3).contains(&parts.len()).then_some(parts)
}

fn same_date(original: &str, cell: &str) -> bool {
    let (Some(was), Some(mut is)) = (date_parts(original), date_parts(cell)) else {
        return false;
    };
    // Only English month names are read as months in the original: `web-01` is no date.
    let was: Option<Vec<u32>> = was.into_iter().collect();
    let Some(was) = was else { return false };
    if is.len() < was.len() || is.iter().filter(|p| p.is_none()).count() > 1 {
        return false;
    }
    for part in was {
        let found = is.iter().position(|p| *p == Some(part)).or_else(|| {
            is.iter()
                .position(|p| p.is_none() && (1..=12).contains(&part))
        });
        match found {
            Some(n) => drop(is.remove(n)),
            None => return false,
        }
    }
    // A day or a year the original did not have.
    is.len() <= 1
}

/// A regional code page turns every letter it lacks into something else; the ASCII part survives.
fn same_letters(original: &str, cell: &str) -> bool {
    if original.is_ascii() {
        return false;
    }
    let mut pattern = String::from("^");
    let mut foreign = 0;
    for c in original.chars().map(Some).chain([None]) {
        match c {
            Some(c) if !c.is_ascii() => foreign += 1,
            _ => {
                if foreign > 0 {
                    // Some code pages take two bytes for a letter.
                    pattern.push_str(&format!(".{{1,{}}}", foreign * 2));
                    foreign = 0;
                }
                if let Some(c) = c {
                    pattern.push_str(&regex::escape(&c.to_string()));
                }
            }
        }
    }
    pattern.push('$');
    regex::Regex::new(&pattern).is_ok_and(|r| r.is_match(cell))
}

#[cfg(test)]
mod tests {
    use super::same_after_spreadsheet as same;

    #[test]
    fn known_rewrites_match_and_other_names_do_not() {
        for (was, is) in [
            ("00123", "123"),
            ("1234567890123456789", "1.23457E+18"),
            ("1e5", "100000"),
            ("1e5", "1,00E+05"),
            ("true", "TRUE"),
            ("false", "FALSCH"),
            ("MAR1", "01-Mar"),
            ("MAR1", "01.03.2026"),
            ("sept2", "2-Sep"),
            ("2026-01-05", "05/01/2026"),
            ("mar1", "1. Mrz"),
        ] {
            assert!(same(was, is, false), "{was} {is}");
        }
        for (was, is) in [
            ("00123", "124"),
            ("1234567890123456789", "1.23458E+18"),
            ("true", "FALSE"),
            ("MAR1", "02-Mar"),
            ("web-01", "db-01"),
            ("ann", "bob"),
            ("ann", "123"),
            ("app1", "app2"),
            ("jürgen", "jorgen"),
        ] {
            assert!(!same(was, is, false), "{was} {is}");
        }
        assert!(same("jürgen", "j?rgen", true));
        assert!(same("Иван.p", "Èâàí.p", true));
        assert!(!same("jürgen", "j?rger", true));
        assert!(!same("jurgen", "j?rgen", true));
    }
}
