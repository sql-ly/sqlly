//! What a capacity unit costs, so every surface turns CU seconds into money
//! the same way.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Where a price came from, shown next to every amount.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum PriceSource {
    /// The public Azure Retail Prices API.
    RetailApi { fetched_at: DateTime<Utc> },
    /// Typed by the user, such as a negotiated rate.
    #[default]
    Entered,
}

/// Pay-as-you-go price of one capacity unit for one hour.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CuPrice {
    pub per_cu_hour: f64,
    /// ISO 4217 code, such as `USD`.
    pub currency: String,
    /// Azure region name, such as `eastus2`.
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub source: PriceSource,
}

impl CuPrice {
    /// The list-price value of `cu_seconds`. It is a share of a capacity
    /// already paid for, not an extra charge.
    pub fn amount_for_cu_seconds(&self, cu_seconds: f64) -> f64 {
        cu_seconds / 3600.0 * self.per_cu_hour
    }
}

/// `1,234.50 USD`. Amounts under one keep four decimals, so a small cost
/// does not read as nothing.
pub fn format_amount(amount: f64, currency: &str) -> String {
    let decimals = if amount != 0.0 && amount.abs() < 1.0 {
        4
    } else {
        2
    };
    let plain = format!("{:.decimals$}", amount.abs());
    let (whole, fraction) = plain.split_once('.').unwrap_or((&plain, ""));
    let mut grouped = String::new();
    for (i, digit) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    let sign = if amount < 0.0 { "-" } else { "" };
    format!("{sign}{grouped}.{fraction} {currency}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_group_thousands_and_keep_small_ones_visible() {
        assert_eq!(format_amount(1234567.891, "USD"), "1,234,567.89 USD");
        assert_eq!(format_amount(-262.8, "EUR"), "-262.80 EUR");
        assert_eq!(format_amount(0.02, "USD"), "0.0200 USD");
        assert_eq!(format_amount(0.0, "USD"), "0.00 USD");
        assert_eq!(format_amount(999.0, "USD"), "999.00 USD");
    }

    #[test]
    fn an_hour_of_one_unit_costs_the_hourly_price() {
        let price = CuPrice {
            per_cu_hour: 0.18,
            currency: "USD".into(),
            region: "eastus2".into(),
            source: PriceSource::Entered,
        };
        assert!((price.amount_for_cu_seconds(3600.0) - 0.18).abs() < 1e-9);
        assert_eq!(price.amount_for_cu_seconds(0.0), 0.0);
    }
}
