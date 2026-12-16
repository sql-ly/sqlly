//! The one set of number formatters every Lance tool uses in prose, status
//! announcements and text grid cells, so a count, a size or a distance reads
//! the same wherever it appears and follows the UI language (5,120 and
//! 452.1 KiB in English; 5.120 and 452,1 KiB in German). Counts of rows,
//! vectors and files go through [`crate::localization::count`]; versions,
//! ids and seeds keep their plain digits.

use crate::localization::count;

/// A byte size in binary units with one decimal above bytes ("512 B",
/// "452.1 KiB", "2.4 MiB"), with the language's decimal mark.
pub(in crate::lance) fn bytes(value: u64) -> String {
    const KIB: f64 = 1024.0;
    const UNITS: [&str; 3] = [
        "lance.units.size_kib",
        "lance.units.size_mib",
        "lance.units.size_gib",
    ];
    if value < 1024 {
        return crate::localization::format("lance.units.size_bytes", &[("size", &count(value))]);
    }
    let mut size = value as f64 / KIB;
    let mut unit = 0;
    // Step up before the one-decimal rounding would print "1024.0".
    while size >= KIB - 0.05 && unit < UNITS.len() - 1 {
        size /= KIB;
        unit += 1;
    }
    crate::localization::format(
        UNITS[unit],
        &[("size", &crate::localization::decimal(size, 1))],
    )
}

/// Decimals of every distance and score, in text and in grid columns alike.
pub(in crate::lance) const SCORE_DECIMALS: usize = 4;

/// A distance or score as text (Search, Detective, Search Lab, Media):
/// [`SCORE_DECIMALS`] decimals with the language's decimal mark, exactly as
/// the grid beside it shows the value (an exact match is 0.0000), and
/// scientific notation for non-zero magnitudes that would round to 0.0000.
pub(in crate::lance) fn distance(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value != 0.0 && value.abs() < 0.000_05 {
        let mark = sqlly_i18n::current_language().number_separators().decimal;
        return format!("{value:.2e}").replacen('.', &mark.to_string(), 1);
    }
    crate::localization::decimal(value, SCORE_DECIMALS)
}

/// The decimal mark and digit grouping of the results grid (Settings →
/// Results formatting). Number text inside a Lance grid uses these, not the
/// UI language's, so it reads like the numeric cells beside it and like
/// every other result grid in the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GridMarks {
    decimal: char,
    group: Option<char>,
}

impl GridMarks {
    /// Read once per short burst: a grid rebuild formats many cells, and
    /// the setting lives in a file.
    fn current() -> Self {
        use std::cell::Cell;
        use std::time::{Duration, Instant};
        thread_local! {
            static CACHE: Cell<Option<(Instant, GridMarks)>> = const { Cell::new(None) };
        }
        CACHE.with(|cache| {
            if let Some((read, marks)) = cache.get()
                && read.elapsed() < Duration::from_secs(1)
            {
                return marks;
            }
            let prefs = crate::preferences::ResultFormattingPreferences::load();
            let number = crate::grid_bridge::decimal_number_format(&prefs.defaults.decimal_format);
            let marks = GridMarks {
                decimal: number.decimal_char,
                group: number.thousands_separator.then_some(number.thousands_char),
            };
            cache.set(Some((Instant::now(), marks)));
            marks
        })
    }

    fn decimal(self, value: f64, places: usize) -> String {
        if !value.is_finite() {
            return value.to_string();
        }
        let fixed = format!("{:.*}", places, value.abs());
        let (whole, fraction) = fixed.split_once('.').unwrap_or((fixed.as_str(), ""));
        let mut out = String::with_capacity(fixed.len() + whole.len() / 3 + 1);
        // A value that rounds to zero reads 0, not -0.
        if value < 0.0 && fixed.chars().any(|c| c.is_ascii_digit() && c != '0') {
            out.push('-');
        }
        match self.group {
            Some(group) if whole.len() > 3 => {
                for (index, digit) in whole.chars().enumerate() {
                    if index > 0 && (whole.len() - index).is_multiple_of(3) {
                        out.push(group);
                    }
                    out.push(digit);
                }
            }
            _ => out.push_str(whole),
        }
        if !fraction.is_empty() {
            out.push(self.decimal);
            out.push_str(fraction);
        }
        out
    }
}

/// A decimal for a Lance grid cell or a chart beside one, with the results
/// grid's decimal mark and grouping (see [`GridMarks`]).
pub(in crate::lance) fn grid_decimal(value: f64, places: usize) -> String {
    GridMarks::current().decimal(value, places)
}

/// A count for a Lance grid cell, grouped like the results grid's numbers.
pub(in crate::lance) fn grid_count(value: impl crate::localization::CountValue) -> String {
    GridMarks::current().decimal(value.as_i128() as f64, 0)
}

/// [`distance`] for a grid cell: [`SCORE_DECIMALS`] decimals with the
/// results grid's decimal mark, and scientific notation for a non-zero
/// value that would round to 0.0000.
pub(in crate::lance) fn grid_distance(value: f64) -> String {
    let marks = GridMarks::current();
    if value.is_finite() && value != 0.0 && value.abs() < 0.000_05 {
        return format!("{value:.2e}").replacen('.', &marks.decimal.to_string(), 1);
    }
    marks.decimal(value, SCORE_DECIMALS)
}

/// A grid value with at most `places` decimals and no trailing zeros
/// ("3", "0.6309"), with the results grid's decimal mark.
pub(in crate::lance) fn grid_trimmed(value: f64, places: usize) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let fixed = format!("{value:.places$}");
    let trimmed = if fixed.contains('.') {
        fixed.trim_end_matches('0').trim_end_matches('.')
    } else {
        fixed.as_str()
    };
    let decimals = trimmed.split_once('.').map_or(0, |(_, frac)| frac.len());
    GridMarks::current().decimal(value, decimals)
}

/// Milliseconds in a grid cell the way prose writes them (two decimals,
/// trailing zeros dropped, whole from 100 ms up), with the results grid's
/// decimal mark.
pub(in crate::lance) fn grid_ms(ms: f64) -> String {
    if ms.is_finite() && ms.abs() >= 100.0 {
        return grid_decimal(ms, 0);
    }
    grid_trimmed(ms, 2)
}

#[cfg(test)]
mod tests {
    use super::{GridMarks, bytes, count, distance};

    #[test]
    fn grid_numbers_follow_the_grid_marks_not_the_language() {
        let _german = crate::localization::test_language(sqlly_i18n::Language::German);
        let period = GridMarks {
            decimal: '.',
            group: Some(','),
        };
        assert_eq!(period.decimal(0.0004, 4), "0.0004");
        assert_eq!(period.decimal(25_000.0, 0), "25,000");
        assert_eq!(period.decimal(-1234.56789, 4), "-1,234.5679");
        assert_eq!(period.decimal(-0.00001, 4), "0.0000");
        let comma = GridMarks {
            decimal: ',',
            group: None,
        };
        assert_eq!(comma.decimal(2.29134, 4), "2,2913");
        assert_eq!(comma.decimal(25_000.0, 0), "25000");
    }

    #[test]
    fn distances_share_the_grid_precision_and_tiny_values_stay_visible() {
        let _english = crate::localization::test_language(sqlly_i18n::Language::English);
        assert_eq!(distance(0.12), "0.1200");
        assert_eq!(distance(13.902839), "13.9028");
        assert_eq!(distance(0.0004), "0.0004");
        assert_eq!(distance(0.000012), "1.20e-5");
        assert_eq!(distance(0.0), "0.0000");
        assert_eq!(distance(-0.5), "-0.5000");
        assert_eq!(distance(0.123_456_789), "0.1235");
    }

    #[test]
    fn distances_use_the_language_decimal_mark() {
        let _german = crate::localization::test_language(sqlly_i18n::Language::German);
        assert_eq!(distance(0.12), "0,1200");
        assert_eq!(distance(0.000012), "1,20e-5");
        assert_eq!(distance(0.0), "0,0000");
        assert_eq!(distance(0.0001), "0,0001");
    }

    #[test]
    fn counts_and_sizes_follow_the_language() {
        {
            let _english = crate::localization::test_language(sqlly_i18n::Language::English);
            assert_eq!(count(5120_u64), "5,120");
            assert_eq!(bytes(512), "512 B");
            assert_eq!(bytes(462_971), "452.1 KiB");
            assert_eq!(bytes(1_048_575), "1.0 MiB");
            assert_eq!(bytes(5 * 1024 * 1024 * 1024 / 2), "2.5 GiB");
        }
        let _german = crate::localization::test_language(sqlly_i18n::Language::German);
        assert_eq!(count(5120_u64), "5.120");
        assert!(bytes(462_971).starts_with("452,1"), "{}", bytes(462_971));
    }
}
