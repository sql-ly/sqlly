//! Changes that can move a Fabric bill.
//!
//! Microsoft publishes no feed of billing changes. Two kinds are found by
//! comparing: list prices with the ones read before, and closed days of
//! usage with an earlier read ([`super::chargeback::restated_days`]). The
//! rest are documented changes, each with its page.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;

use super::facts;
use super::retail::{RetailMeter, RetailPrices};

/// Where Microsoft says it announces rate changes.
pub const RELEASE_NOTES_URL: &str = "https://aka.ms/fabricrm";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PriceChange {
    pub meter: String,
    /// `None` when the meter is new.
    pub before: Option<f64>,
    /// `None` when the meter is gone.
    pub after: Option<f64>,
    pub effective: Option<DateTime<Utc>>,
}

/// Meters whose price differs between two reads, largest change first.
/// Empty for reads of different regions or currencies.
pub fn price_changes(before: &RetailPrices, after: &RetailPrices) -> Vec<PriceChange> {
    if before.region != after.region || before.currency != after.currency {
        return Vec::new();
    }
    // Two products can use one meter name, each at its own price.
    let find = |p: &RetailPrices, like: &RetailMeter| {
        p.meters
            .iter()
            .find(|m| {
                m.meter == like.meter
                    && m.product == like.product
                    && m.unit == like.unit
                    && m.reservation_years == like.reservation_years
            })
            .map(|m| m.price)
    };
    let label = |name: &str, years: Option<u32>| match years {
        Some(y) => format!("{name} ({y}-year reservation)"),
        None => name.to_string(),
    };
    let mut out: Vec<PriceChange> = after
        .meters
        .iter()
        .filter_map(|m| {
            let old = find(before, m);
            (old != Some(m.price)).then(|| PriceChange {
                meter: label(&m.meter, m.reservation_years),
                before: old,
                after: Some(m.price),
                effective: m.effective,
            })
        })
        .chain(
            before
                .meters
                .iter()
                .filter(|m| find(after, m).is_none())
                .map(|m| PriceChange {
                    meter: label(&m.meter, m.reservation_years),
                    before: Some(m.price),
                    after: None,
                    effective: None,
                }),
        )
        .collect();
    let size = |c: &PriceChange| match (c.before, c.after) {
        (Some(b), Some(a)) if b > 0.0 => ((a - b) / b).abs(),
        _ => 0.0,
    };
    out.sort_by(|a, b| size(b).total_cmp(&size(a)));
    out.dedup();
    out
}

/// A change Microsoft documented. The text lives in the caller's catalog
/// under `id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Documented {
    pub id: &'static str,
    /// The day it starts, or the first of the month when only a month is
    /// given.
    pub from: NaiveDate,
    /// Can raise usage or cost, not only how it is shown.
    pub can_cost_more: bool,
    pub url: &'static str,
    /// English text for the command line and MCP.
    pub text: &'static str,
}

const fn day(year: i32, month: u32, day: u32) -> NaiveDate {
    match NaiveDate::from_ymd_opt(year, month, day) {
        Some(d) => d,
        None => NaiveDate::MIN,
    }
}

/// Read 2026-12-27, newest first.
pub const DOCUMENTED: [Documented; 3] = [
    Documented {
        id: "onelake_spark",
        from: day(2026, 11, 15),
        can_cost_more: true,
        url: facts::ONELAKE_CONSUMPTION_URL,
        text: "OneLake operations that Spark workloads cause are now reported in full. The rates did not change, but workloads with many of these operations can show higher usage.",
    },
    Documented {
        id: "onelake_names",
        from: day(2026, 5, 1),
        can_cost_more: false,
        url: facts::ONELAKE_CONSUMPTION_URL,
        text: "OneLake operations via proxy and via redirect are reported under one name. Reports that filter on the old names miss usage.",
    },
    Documented {
        id: "ai_split",
        from: day(2026, 3, 17),
        can_cost_more: false,
        url: "https://learn.microsoft.com/en-us/fabric/enterprise/fabric-operations",
        text: "AI Functions and AI Services are reported as separate operations. The rates did not change.",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn prices(region: &str, meters: &[(&str, f64)]) -> RetailPrices {
        RetailPrices {
            region: region.into(),
            currency: "USD".into(),
            fetched_at: Utc::now(),
            meters: meters
                .iter()
                .map(|(m, p)| RetailMeter {
                    meter: m.to_string(),
                    product: "Fabric Capacity".into(),
                    price: *p,
                    unit: "1 Hour".into(),
                    reservation_years: None,
                    effective: None,
                })
                .collect(),
        }
    }

    #[test]
    fn changed_new_and_dropped_meters_are_found() {
        let old = prices(
            "eastus",
            &[("a", 1.0), ("b", 1.0), ("c", 1.0), ("gone", 1.0)],
        );
        let new = prices(
            "eastus",
            &[("a", 1.0), ("b", 1.1), ("c", 2.0), ("new", 3.0)],
        );
        let found = price_changes(&old, &new);
        assert_eq!(found[0].meter, "c");
        assert_eq!(found[1].meter, "b");
        assert_eq!(found.len(), 4);
        assert!(found.iter().any(|c| c.meter == "gone" && c.after.is_none()));
        assert!(found.iter().any(|c| c.meter == "new" && c.before.is_none()));
    }

    #[test]
    fn two_products_with_one_meter_name_are_not_a_change() {
        let mut p = prices("eastus", &[("a", 1.0), ("a", 2.0)]);
        p.meters[1].product = "Other".into();
        assert!(price_changes(&p, &p).is_empty());
    }

    #[test]
    fn another_region_is_not_a_price_change() {
        let a = prices("eastus", &[("a", 1.0)]);
        assert!(price_changes(&a, &prices("westus", &[("a", 2.0)])).is_empty());
        assert!(price_changes(&a, &a).is_empty());
    }

    #[test]
    fn documented_changes_have_a_date_and_a_page() {
        for d in DOCUMENTED {
            assert!(d.from > day(2020, 1, 1));
            assert!(d.url.starts_with("https://learn.microsoft.com/"));
        }
    }
}
