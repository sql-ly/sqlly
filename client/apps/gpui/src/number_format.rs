//! Shared number formatting for tool panes: digit grouping, byte sizes on
//! one base, and durations. Pure, so every caller shows the same figure for
//! the same number.
//!
//! Byte sizes are decimal (1 MB = 1,000,000 bytes), the base Kusto's own
//! size thresholds and the Extent X-ray buckets use; a pane that mixed this
//! with 1024-based figures showed two different "MB" values for one count.

/// Decimal unit labels, smallest first.
pub const BYTE_UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
/// Bytes per step between [`BYTE_UNITS`].
pub const BYTE_BASE: f64 = 1000.0;

/// `1234567` → `1,234,567`.
pub fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// At most one decimal, dropped when it is zero (`31`, `7.3`). A value that
/// is not finite reads as `0`.
pub fn trim_number(v: f64) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let rounded = (v * 10.0).round() / 10.0;
    if rounded == 0.0 {
        "0".to_string()
    } else if (rounded - rounded.trunc()).abs() < f64::EPSILON {
        format!("{rounded:.0}")
    } else {
        format!("{rounded:.1}")
    }
}

/// `bytes` scaled into the largest unit that keeps it at or above 1:
/// `(value in that unit, index into BYTE_UNITS)`.
fn scale_bytes(bytes: f64) -> (f64, usize) {
    let mut size = bytes.abs();
    let mut unit = 0;
    while size >= BYTE_BASE && unit < BYTE_UNITS.len() - 1 {
        size /= BYTE_BASE;
        unit += 1;
    }
    (size, unit)
}

/// Decimal byte size without a trailing `.0` (`512 B`, `4 MB`, `1.5 GB`).
pub fn short_bytes(n: u64) -> String {
    short_bytes_f64(n as f64)
}

/// [`short_bytes`] for a magnitude held as a float (a median, a delta).
/// Negative and non-finite input is written as its absolute value / zero.
pub fn short_bytes_f64(bytes: f64) -> String {
    let bytes = if bytes.is_finite() { bytes.abs() } else { 0.0 };
    let (size, unit) = scale_bytes(bytes);
    if unit == 0 {
        format!("{} {}", group_digits(size as u64), BYTE_UNITS[0])
    } else {
        format!("{} {}", trim_number(size), BYTE_UNITS[unit])
    }
}

/// `bytes` rounded the way [`short_bytes_f64`] shows it, so a difference of
/// two sizes can be taken between the figures as shown.
pub fn bytes_as_shown(bytes: f64) -> f64 {
    if !bytes.is_finite() {
        return 0.0;
    }
    let (size, unit) = scale_bytes(bytes);
    let scale = BYTE_BASE.powi(unit as i32);
    let shown = if unit == 0 {
        size.trunc()
    } else {
        (size * 10.0).round() / 10.0 * scale
    };
    shown.copysign(bytes)
}

/// A duration in milliseconds: `12.3 ms` under a second, `1.50 s` above.
pub fn millis(ms: f64) -> String {
    if ms.abs() < 1000.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

/// `ms` rounded the way [`millis`] shows it.
pub fn millis_as_shown(ms: f64) -> f64 {
    if ms.abs() < 1000.0 {
        (ms * 10.0).round() / 10.0
    } else {
        // Seconds to two places: ten-millisecond steps.
        (ms / 10.0).round() * 10.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_are_grouped_in_threes() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1_000), "1,000");
        assert_eq!(group_digits(1_234_567), "1,234,567");
        assert_eq!(group_digits(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn trimmed_numbers_drop_a_zero_decimal_and_never_print_nan() {
        assert_eq!(trim_number(31.0), "31");
        assert_eq!(trim_number(7.25), "7.3");
        assert_eq!(trim_number(f64::NAN), "0");
        assert_eq!(trim_number(f64::INFINITY), "0");
        // Past i64: still digits, not a saturated cast.
        assert_eq!(trim_number(1e19), "10000000000000000000");
    }

    #[test]
    fn byte_sizes_use_one_decimal_base() {
        assert_eq!(short_bytes(512), "512 B");
        assert_eq!(short_bytes(999), "999 B");
        assert_eq!(short_bytes(1_000), "1 KB");
        assert_eq!(short_bytes(4_000_000), "4 MB");
        assert_eq!(short_bytes(1_500_000_000), "1.5 GB");
        assert_eq!(short_bytes(u64::MAX), "18446.7 PB");
        assert_eq!(short_bytes_f64(-2_500_000.0), "2.5 MB");
        assert_eq!(short_bytes_f64(f64::NAN), "0 B");
    }

    #[test]
    fn as_shown_matches_the_printed_figure() {
        assert_eq!(bytes_as_shown(1_549_000.0), 1_500_000.0);
        assert_eq!(bytes_as_shown(512.7), 512.0);
        assert_eq!(bytes_as_shown(-1_549_000.0), -1_500_000.0);
        assert_eq!(millis_as_shown(6.24), 6.2);
        assert_eq!(millis_as_shown(1_234.0), 1_230.0);
        assert_eq!(millis(6.24), "6.2 ms");
        assert_eq!(millis(1_234.0), "1.23 s");
    }
}
