//! chrono ↔ jiff conversions for gpui-component's date pickers.
//!
//! gpui-component 0.11 moved its calendar and date picker from chrono to
//! jiff civil types. SQLly keeps chrono everywhere else, so the two widgets
//! that use a picker (the row editor and notebook parameters) convert here.

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use jiff::civil;

pub fn to_picker_date(date: NaiveDate) -> Option<civil::Date> {
    civil::Date::new(
        i16::try_from(date.year()).ok()?,
        date.month() as i8,
        date.day() as i8,
    )
    .ok()
}

pub fn from_picker_date(date: civil::Date) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(
        i32::from(date.year()),
        date.month() as u32,
        date.day() as u32,
    )
}

pub fn to_picker_date_time(value: NaiveDateTime) -> Option<civil::DateTime> {
    let time = value.time();
    let time = civil::Time::new(
        time.hour() as i8,
        time.minute() as i8,
        time.second() as i8,
        // chrono folds a leap second into nanoseconds past 1e9.
        time.nanosecond().min(999_999_999) as i32,
    )
    .ok()?;
    Some(to_picker_date(value.date())?.to_datetime(time))
}

pub fn from_picker_date_time(value: civil::DateTime) -> Option<NaiveDateTime> {
    let time = NaiveTime::from_hms_nano_opt(
        value.hour() as u32,
        value.minute() as u32,
        value.second() as u32,
        value.subsec_nanosecond() as u32,
    )?;
    Some(from_picker_date(value.date())?.and_time(time))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        for (y, m, d) in [(2026, 11, 25), (1, 1, 1), (2024, 2, 29), (9999, 12, 31)] {
            let date = NaiveDate::from_ymd_opt(y, m, d).unwrap();
            let picked = to_picker_date(date).unwrap();
            assert_eq!(picked.to_string(), date.format("%Y-%m-%d").to_string());
            assert_eq!(from_picker_date(picked), Some(date));
        }
    }

    #[test]
    fn years_outside_the_picker_range_are_none() {
        assert_eq!(
            to_picker_date(NaiveDate::from_ymd_opt(10_000, 1, 1).unwrap()),
            None
        );
        assert_eq!(
            to_picker_date(NaiveDate::from_ymd_opt(-10_000, 1, 1).unwrap()),
            None
        );
    }

    #[test]
    fn date_times_round_trip() {
        let value = NaiveDate::from_ymd_opt(2026, 11, 25)
            .unwrap()
            .and_hms_nano_opt(13, 45, 7, 120_000_000)
            .unwrap();
        let picked = to_picker_date_time(value).unwrap();
        assert_eq!(picked.to_string(), "2026-11-25T13:45:07.12");
        assert_eq!(from_picker_date_time(picked), Some(value));
    }
}
