//! Extent X-ray number and time formatting. Counts, sizes and trimmed
//! decimals are the app-wide [`crate::number_format`] ones, so a size here
//! reads the same as in the Stats tab.

use chrono::{DateTime, Utc};

pub use crate::number_format::{group_digits, short_bytes, trim_number};

pub(super) fn format_ratio(v: f64) -> String {
    format!("{}×", trim_number(v))
}

pub(super) fn format_pct(v: f64) -> String {
    format!("{}%", trim_number(v))
}

pub(super) fn format_dt(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d %H:%M UTC").to_string()
}

pub(super) fn format_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(format_dt)
        .unwrap_or_default()
}
