//! Exact decimals for money and quantities: an integer count of billionths,
//! so adding a thousand small prices cannot drift.

use serde::{Deserialize, Serialize};

const SCALE: i128 = 1_000_000_000;
const PLACES: i32 = 9;
/// Largest value read from text. Two of these still multiply without
/// overflowing the wide intermediate for any quantity a bill can hold.
const MAX_WHOLE: i128 = 1_000_000_000_000;

/// A decimal with nine places, never negative when parsed.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct Decimal(i128);

/// `n / d` rounded half away from zero, for `n >= 0` and `d > 0`.
fn div_round(n: i128, d: i128) -> i128 {
    n / d + i128::from(n % d >= d - d / 2)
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

    /// `self * part / whole`, for sharing an amount out. `None` when `whole`
    /// is zero or the product is out of range.
    pub fn share(self, part: u64, whole: u64) -> Option<Self> {
        if whole == 0 {
            return None;
        }
        self.0
            .checked_mul(i128::from(part))
            .map(|n| Self(div_round(n, i128::from(whole))))
    }

    /// Bytes as tebibytes (2^40), what BigQuery prices.
    pub fn tib(bytes: u64) -> Self {
        Self(div_round(i128::from(bytes) * SCALE, 1 << 40))
    }

    /// What `bytes` cost at `self` per tebibyte, without rounding the size
    /// first.
    pub fn for_bytes(self, bytes: u64) -> Option<Self> {
        self.0
            .checked_mul(i128::from(bytes))
            .map(|n| Self(div_round(n, 1 << 40)))
    }

    /// How many bytes `budget` buys at `self` per tebibyte, rounded down.
    /// `None` for a free price.
    pub fn bytes_for(self, budget: Self) -> Option<u64> {
        if self.0 <= 0 {
            return None;
        }
        u64::try_from(budget.0.checked_mul(1 << 40)? / self.0).ok()
    }

    /// `self` as a whole percentage of `whole`, rounded down so that 100
    /// means reached.
    pub fn percent_of(self, whole: Self) -> Option<u64> {
        if whole.0 <= 0 {
            return None;
        }
        u64::try_from(self.0.checked_mul(100)? / whole.0).ok()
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
}

/// Exact, with as many places as it needs and at least two.
impl std::fmt::Display for Decimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let places = self.places();
        let fraction = format!("{:09}", self.0 % SCALE);
        write!(f, "{}.{}", self.0 / SCALE, &fraction[..places])
    }
}

impl From<Decimal> for String {
    fn from(value: Decimal) -> Self {
        value.to_string()
    }
}

impl TryFrom<String> for Decimal {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        Self::parse(&text).ok_or_else(|| format!("not an amount: {text}"))
    }
}

/// An amount and its currency. Two currencies are never added.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    pub amount: Decimal,
    pub currency: String,
}

impl std::fmt::Display for Money {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.amount, self.currency)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        Decimal::parse(text).unwrap()
    }

    #[test]
    fn parses_prices_exactly_and_refuses_the_rest() {
        assert_eq!(d("6.25").0, 6_250_000_000);
        assert_eq!(d("1e-7").0, 100);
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
        for _ in 0..100_000 {
            sum = sum.plus(d("0.1")).unwrap();
        }
        assert_eq!(sum, Decimal::whole(10_000));
    }

    #[test]
    fn bytes_are_priced_by_the_tebibyte() {
        assert_eq!(d("6.25").for_bytes(1 << 40), Some(d("6.25")));
        assert_eq!(d("6.25").for_bytes(1 << 39), Some(d("3.125")));
        assert_eq!(Decimal::tib(3 << 39), d("1.5"));
        assert!(!d("6.25").for_bytes(10 << 20).unwrap().is_zero());
        assert!(Decimal::whole(1_000_000).for_bytes(u64::MAX).is_some());
    }

    #[test]
    fn shares_and_percentages() {
        assert_eq!(d("9").share(1, 3), Some(d("3")));
        assert_eq!(d("9").share(1, 0), None);
        assert_eq!(d("99.99").percent_of(d("100")), Some(99));
        assert_eq!(d("100").percent_of(d("100")), Some(100));
        assert_eq!(d("1").percent_of(Decimal::ZERO), None);
        assert_eq!(d("1").less(d("2")), Decimal::ZERO);
    }

    #[test]
    fn text_round_trips() {
        for text in ["0.00", "6.25", "0.000000001", "1200.50"] {
            assert_eq!(d(text).to_string(), text);
            let json = serde_json::to_string(&d(text)).unwrap();
            assert_eq!(serde_json::from_str::<Decimal>(&json).unwrap(), d(text));
        }
    }
}
