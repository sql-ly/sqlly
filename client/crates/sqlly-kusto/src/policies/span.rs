//! Time spans, in the .NET form policies store (`30.00:00:00`) and the KQL
//! form commands take (`30d`).

/// A span in 100-nanosecond ticks, the unit the service uses. Never negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Span(i64);

const MILLISECOND: i64 = 10_000;
const SECOND: i64 = 1_000 * MILLISECOND;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

impl Span {
    pub const ZERO: Self = Self(0);
    /// `TimeSpan.MaxValue`, which policies use for "no limit".
    pub const MAX: Self = Self(i64::MAX);
    /// The documented default soft-delete period, 1,000 years.
    pub const DEFAULT_RETENTION: Self = Self(365_000 * DAY);

    pub const fn seconds(seconds: i64) -> Self {
        Self(seconds * SECOND)
    }

    pub const fn days(days: i64) -> Self {
        Self(days * DAY)
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Past any real age: `TimeSpan.MaxValue`, or the 1,000-year default.
    pub fn is_unlimited(self) -> bool {
        self >= Self::DEFAULT_RETENTION
    }

    /// Either form: `30d`, `1.5h`, `90m`, `30.00:00:00`, `00:05:00`. A bare
    /// number is refused, because .NET reads it as days and KQL does not.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.contains(':') {
            return Self::parse_clock(text);
        }
        if text == "0" {
            return Some(Self::ZERO);
        }
        let split = text.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (number, unit) = text.split_at(split);
        let ticks = match unit.trim() {
            "d" | "day" | "days" => DAY,
            "h" | "hr" | "hour" | "hours" => HOUR,
            "m" | "min" | "minute" | "minutes" => MINUTE,
            "s" | "sec" | "second" | "seconds" => SECOND,
            "ms" => MILLISECOND,
            _ => return None,
        };
        if let Ok(whole) = number.parse::<i64>() {
            return whole.checked_mul(ticks).map(Self);
        }
        let value = number.parse::<f64>().ok()? * ticks as f64;
        (value.is_finite() && value < 9e18).then(|| Self(value.round() as i64))
    }

    /// `[d.]hh:mm[:ss[.fffffff]]`.
    fn parse_clock(text: &str) -> Option<Self> {
        let mut parts = text.split(':');
        let (first, minutes) = (parts.next()?, parts.next()?);
        let seconds = parts.next().unwrap_or("0");
        if parts.next().is_some() {
            return None;
        }
        let (days, hours) = first.split_once('.').unwrap_or(("0", first));
        let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
        let number = |text: &str| -> Option<i64> {
            (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
                .then(|| text.parse().ok())
                .flatten()
        };
        let (days, hours) = (number(days)?, number(hours)?);
        let (minutes, seconds) = (number(minutes)?, number(seconds)?);
        if hours > 23 || minutes > 59 || seconds > 59 || fraction.len() > 7 {
            return None;
        }
        let ticks = if fraction.is_empty() {
            0
        } else {
            number(&format!("{fraction:0<7}"))?
        };
        days.checked_mul(DAY)?
            .checked_add(hours * HOUR + minutes * MINUTE + seconds * SECOND + ticks)
            .map(Self)
    }

    /// The form a policy's JSON takes.
    pub fn dotnet(self) -> String {
        let (days, rest) = (self.0 / DAY, self.0 % DAY);
        let clock = format!(
            "{:02}:{:02}:{:02}",
            rest / HOUR,
            rest % HOUR / MINUTE,
            rest % MINUTE / SECOND
        );
        let ticks = rest % SECOND;
        let mut out = if days > 0 {
            format!("{days}.{clock}")
        } else {
            clock
        };
        if ticks > 0 {
            out.push_str(&format!(".{ticks:07}"));
        }
        out
    }

    /// The form a KQL command takes, exact to the tick.
    pub fn kql(self) -> String {
        for (unit, suffix) in [
            (DAY, "d"),
            (HOUR, "h"),
            (MINUTE, "m"),
            (SECOND, "s"),
            (MILLISECOND, "ms"),
        ] {
            if self.0 % unit == 0 {
                return format!("{}{suffix}", self.0 / unit);
            }
        }
        format!("time({})", self.dotnet())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_forms_read_and_write_the_same_span() {
        for (text, dotnet, kql) in [
            ("30d", "30.00:00:00", "30d"),
            ("30.00:00:00", "30.00:00:00", "30d"),
            ("1.5h", "01:30:00", "90m"),
            ("00:05:00", "00:05:00", "5m"),
            ("36h", "1.12:00:00", "36h"),
            ("0", "00:00:00", "0d"),
            ("00:00:00.5", "00:00:00.5000000", "500ms"),
            (
                "00:00:00.0000001",
                "00:00:00.0000001",
                "time(00:00:00.0000001)",
            ),
        ] {
            let span = Span::parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(span.dotnet(), dotnet, "{text}");
            assert_eq!(span.kql(), kql, "{text}");
            assert_eq!(Span::parse(&span.dotnet()), Some(span), "{text}");
        }
    }

    #[test]
    fn the_largest_span_survives() {
        assert_eq!(Span::parse("10675199.02:48:05.4775807"), Some(Span::MAX));
        assert_eq!(Span::MAX.dotnet(), "10675199.02:48:05.4775807");
        assert!(Span::MAX.is_unlimited());
        assert!(Span::parse("365000.00:00:00").is_some_and(Span::is_unlimited));
    }

    #[test]
    fn an_ambiguous_or_broken_span_is_refused() {
        for text in [
            "",
            "30",
            "-1d",
            "d",
            "30 fortnights",
            "25:00:00",
            "00:60:00",
            "1:2:3:4",
            "99999999999d",
            "1.2.3d",
            "-1.00:00:00",
            "00:00:00.12345678",
        ] {
            assert_eq!(Span::parse(text), None, "{text}");
        }
    }
}
