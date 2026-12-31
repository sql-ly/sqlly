//! Exact decimals for money and quantities: an integer count of billionths,
//! so adding a thousand small prices cannot drift.

const SCALE: i128 = 1_000_000_000;
const PLACES: i32 = 9;
/// Largest value read from text. Two of these still multiply without
/// overflowing the wide intermediate for any quantity a bill can hold.
const MAX_WHOLE: i128 = 1_000_000_000_000;

/// A decimal with nine places, never negative when parsed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Decimal(i128);

/// `n / d` rounded half away from zero. `d` is positive.
fn div_round(n: i128, d: i128) -> i128 {
    let half = d / 2;
    if n >= 0 {
        (n / d) + i128::from(n % d >= d - half)
    } else {
        (n / d) - i128::from(-(n % d) >= d - half)
    }
}

impl Decimal {
    pub const ZERO: Self = Self(0);
    pub const ONE: Self = Self(SCALE);

    pub fn whole(n: u64) -> Self {
        Self(i128::from(n) * SCALE)
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Plain or exponent notation (`0.0208`, `1e-7`). `None` for a sign, a
    /// blank, or a number too large to be a price or a quantity.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (mantissa, exponent) = match text.split_once(['e', 'E']) {
            Some((m, e)) => (m, e.parse::<i32>().ok()?),
            None => (text, 0),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{whole}{fraction}");
        if digits.is_empty() || digits.len() > 30 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let digits: i128 = digits.parse().ok()?;
        let shift = PLACES
            .checked_add(exponent)?
            .checked_sub(i32::try_from(fraction.len()).ok()?)?;
        let power = 10_i128.checked_pow(shift.unsigned_abs());
        let value = if shift >= 0 {
            digits.checked_mul(power?)?
        } else {
            power.map_or(0, |p| div_round(digits, p))
        };
        (value <= MAX_WHOLE * SCALE).then_some(Self(value))
    }

    pub fn plus(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    /// `self - other`, or zero when that would be negative.
    pub fn less(self, other: Self) -> Self {
        Self((self.0 - other.0).max(0))
    }

    pub fn times(self, other: Self) -> Option<Self> {
        self.0
            .checked_mul(other.0)
            .map(|n| Self(div_round(n, SCALE)))
    }

    /// `None` when dividing by zero.
    pub fn over(self, other: Self) -> Option<Self> {
        if other.0 <= 0 {
            return None;
        }
        self.0
            .checked_mul(SCALE)
            .map(|n| Self(div_round(n, other.0)))
    }

    /// The smallest whole number not below this one.
    pub fn ceil(self) -> u64 {
        u64::try_from((self.0.max(0) + SCALE - 1) / SCALE).unwrap_or(u64::MAX)
    }

    /// Decimal places needed to show this exactly, from 2 to 9.
    pub fn places(self) -> usize {
        let mut rest = self.0;
        let mut places = 9;
        while places > 2 && rest % 10 == 0 {
            rest /= 10;
            places -= 1;
        }
        places
    }

    /// For showing on screen only. Never add these up.
    pub fn to_display(self) -> f64 {
        self.0 as f64 / SCALE as f64
    }

    /// Billionths, for splitting an amount exactly.
    pub(super) fn units(self) -> i128 {
        self.0
    }

    pub(super) fn from_units(units: i128) -> Self {
        Self(units)
    }
}

/// Bytes as the gigabytes Azure bills storage in (2^30 bytes).
pub fn bytes_to_gb(bytes: u64) -> Decimal {
    Decimal(div_round(i128::from(bytes) * SCALE, 1 << 30))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        Decimal::parse(text).unwrap()
    }

    #[test]
    fn parses_what_the_price_list_sends_exactly() {
        assert_eq!(d("0.019968").units(), 19_968_000);
        assert_eq!(d("2708.0"), Decimal::whole(2708));
        assert_eq!(d("1e-7").units(), 100);
        assert_eq!(d("1.5E2"), Decimal::whole(150));
        assert_eq!(d("0.0000000005").units(), 1);
        assert_eq!(d("1e-60"), Decimal::ZERO);
        for bad in [
            "",
            "-1",
            "+1",
            "1,5",
            "abc",
            "1e99",
            ".",
            "9999999999999",
            "NaN",
        ] {
            assert_eq!(Decimal::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn adding_a_small_price_many_times_does_not_drift() {
        let mut sum = Decimal::ZERO;
        for _ in 0..1_000_000 {
            sum = sum.plus(d("0.1")).unwrap();
        }
        assert_eq!(sum, Decimal::whole(100_000));
    }

    #[test]
    fn multiplies_divides_and_rounds() {
        assert_eq!(d("0.11").times(Decimal::whole(6400)), Some(d("704")));
        assert_eq!(d("1").over(d("3")).unwrap().units(), 333_333_333);
        assert_eq!(d("2").over(d("3")).unwrap().units(), 666_666_667);
        assert_eq!(d("1").over(Decimal::ZERO), None);
        assert_eq!(d("2.000000001").ceil(), 3);
        assert_eq!(d("2").ceil(), 2);
        assert_eq!(d("1").less(d("2")), Decimal::ZERO);
        assert_eq!(bytes_to_gb(3 << 29), d("1.5"));
        assert_eq!((d("5").places(), d("0.019968").places()), (2, 6));
    }
}
