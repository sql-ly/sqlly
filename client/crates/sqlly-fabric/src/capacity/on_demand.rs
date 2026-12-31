//! On-demand billing (preview) against a provisioned capacity.
//! <https://learn.microsoft.com/en-us/fabric/enterprise/on-demand-billing>
//!
//! On-demand usage is billed as it happens, is not smoothed, and gets no
//! reservation discount. An F0 capacity has no units of its own, so all its
//! usage is billed this way.

use serde::Serialize;

use super::cost::monthly;
use super::facts::{Figure, MULTIPLIERS_URL, READ_ON};
use super::price::CuPrice;
use super::retail::RetailPrices;
use super::sku::F_SKU_UNITS;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Workload {
    /// The name in Azure's meter, before ` OD On-Demand Usage CU`.
    pub name: &'static str,
    /// Times the pay-as-you-go rate.
    pub multiplier: Figure,
}

const fn workload(name: &'static str, times: f64) -> Workload {
    Workload {
        name,
        multiplier: Figure {
            value: times,
            url: MULTIPLIERS_URL,
            read_on: READ_ON,
        },
    }
}

/// The workloads people size a capacity for. The multipliers are used only
/// with a price the user typed: Azure's own on-demand rates already
/// include them.
pub static WORKLOADS: [Workload; 14] = [
    workload("Data Warehouse", 1.3),
    workload("Spark Memory Optimized", 1.0),
    workload("Power BI", 3.0),
    workload("SQL database in Microsoft Fabric", 2.0),
    workload("Eventhouse", 1.36),
    workload("Eventstream Processor", 3.0),
    workload("Data Movement", 1.0),
    workload("Data Orchestration", 1.0),
    workload("Dataflows Standard Compute", 1.2),
    workload("dbt job", 1.3),
    workload("Cosmos Database in Microsoft Fabric", 2.0),
    workload("API for GraphQL Query", 2.0),
    workload("user data functions", 2.0),
    workload("Copilot and AI", 1.0),
];

pub fn find_workload(name: &str) -> Option<&'static Workload> {
    WORKLOADS
        .iter()
        .find(|w| w.name.eq_ignore_ascii_case(name.trim()))
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Rate {
    pub per_cu_hour: f64,
    /// Azure's own on-demand rate; otherwise the typed price times the
    /// documented multiplier.
    pub from_azure: bool,
}

pub fn rate(workload: &Workload, price: &CuPrice, retail: Option<&RetailPrices>) -> Rate {
    match retail.and_then(|r| r.on_demand_rate(workload.name)) {
        Some(per_cu_hour) => Rate {
            per_cu_hour,
            from_azure: true,
        },
        None => Rate {
            per_cu_hour: price.per_cu_hour * workload.multiplier.value,
            from_azure: false,
        },
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SkuComparison {
    pub units: u32,
    pub monthly: f64,
    /// CU hours a month at which on demand costs as much as this SKU.
    pub break_even_cu_hours: f64,
    /// The same as a share of what the SKU provides in a month.
    pub break_even_pct: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Comparison {
    pub on_demand_monthly: f64,
    pub skus: Vec<SkuComparison>,
    /// The smallest SKU that provides the CU hours at an even load. A
    /// spiky load needs more.
    pub smallest_that_fits: Option<u32>,
}

impl Comparison {
    /// The SKU that fits costs less than on demand.
    pub fn provisioned_is_cheaper(&self) -> Option<bool> {
        let units = self.smallest_that_fits?;
        let sku = self.skus.iter().find(|s| s.units == units)?;
        Some(sku.monthly < self.on_demand_monthly)
    }
}

/// Compares `usage` in CU hours a month, each with its on-demand rate, with
/// every F SKU at the pay-as-you-go price. `None` without usage.
pub fn compare(price: &CuPrice, usage: &[(f64, Rate)]) -> Option<Comparison> {
    let hours: f64 = usage.iter().map(|(h, _)| h.max(0.0)).sum();
    let on_demand_monthly: f64 = usage.iter().map(|(h, r)| h.max(0.0) * r.per_cu_hour).sum();
    if !(hours > 0.0 && on_demand_monthly > 0.0) {
        return None;
    }
    let blended = on_demand_monthly / hours;
    let per_month = crate::capacity_metrics::HOURS_PER_MONTH;
    let skus = F_SKU_UNITS
        .iter()
        .map(|&units| {
            let monthly = monthly(price, units);
            let break_even_cu_hours = monthly / blended;
            SkuComparison {
                units,
                monthly,
                break_even_cu_hours,
                break_even_pct: break_even_cu_hours / (f64::from(units) * per_month) * 100.0,
            }
        })
        .collect();
    Some(Comparison {
        on_demand_monthly,
        skus,
        smallest_that_fits: super::sku::smallest_f_sku(hours / per_month),
    })
}

#[cfg(test)]
mod tests {
    use super::super::cost::tests::price;
    use super::super::retail::{RetailMeter, RetailPrices};
    use super::*;

    #[test]
    fn azures_rate_is_not_multiplied_again() {
        let power_bi = find_workload("power bi").unwrap();
        let retail = RetailPrices {
            region: "eastus2".into(),
            currency: "USD".into(),
            fetched_at: chrono::Utc::now(),
            meters: vec![RetailMeter {
                meter: "Power BI OD On-Demand Usage CU".into(),
                product: "Fabric Capacity".into(),
                price: 0.54,
                unit: "1 Hour".into(),
                reservation_years: None,
                effective: None,
            }],
        };
        let listed = rate(power_bi, &price(0.18), Some(&retail));
        assert_eq!((listed.per_cu_hour, listed.from_azure), (0.54, true));
        let typed = rate(power_bi, &price(0.18), None);
        assert!((typed.per_cu_hour - 0.54).abs() < 1e-9 && !typed.from_azure);
    }

    #[test]
    fn a_threefold_rate_breaks_even_at_a_third_of_the_sku() {
        let r = Rate {
            per_cu_hour: 0.54,
            from_azure: true,
        };
        let c = compare(&price(0.18), &[(400.0, r)]).unwrap();
        assert_eq!(c.smallest_that_fits, Some(2));
        assert!((c.skus[0].break_even_pct - 100.0 / 3.0).abs() < 1e-6);
        assert!((c.on_demand_monthly - 216.0).abs() < 1e-9);
        // An F2 costs 262.80 a month.
        assert_eq!(c.provisioned_is_cheaper(), Some(false));
        let busy = compare(&price(0.18), &[(1000.0, r)]).unwrap();
        assert_eq!(busy.provisioned_is_cheaper(), Some(true));
        assert_eq!(compare(&price(0.18), &[]), None);
    }
}
