//! Capacity data of the sample tenant. The prices are invented for the
//! sample and marked as entered, never as Azure's.

use chrono::{DateTime, Duration, Utc};

use super::arm::ArmCapacity;
use super::chargeback::{Billing, Usage};
use super::health::{StateChange, Window};
use super::overage::OverageConfig;
use super::price::{CuPrice, PriceSource};
use super::retail::ReservationTerm;
use crate::workspace_meta::Capacity;

const LARKSPUR: &str = crate::sample::CAPACITY;
const REPORTING: &str = "5b0f6c7e-1d24-4f8a-9c3b-7a6e2d915f40";
const UNITS: f64 = 64.0;

pub fn capacities() -> Vec<Capacity> {
    let one = |id: &str, name: &str, sku: &str, state: &str| Capacity {
        id: id.into(),
        display_name: name.into(),
        sku: sku.into(),
        region: "West US 2".into(),
        state: state.into(),
    };
    vec![
        one(LARKSPUR, "Larkspur F64", "F64", "Active"),
        one(REPORTING, "Larkspur Reporting", "F8", "Inactive"),
    ]
}

pub fn arm_capacities() -> Vec<ArmCapacity> {
    [
        ("larkspurf64", "F64", "Active"),
        ("larkspurreporting", "F8", "Paused"),
    ]
    .into_iter()
    .map(|(name, sku, state)| ArmCapacity {
        id: format!(
            "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/larkspur/providers/Microsoft.Fabric/capacities/{name}"
        ),
        name: name.into(),
        location: "westus2".into(),
        sku: sku.into(),
        state: state.into(),
    })
    .collect()
}

pub fn price() -> CuPrice {
    CuPrice {
        per_cu_hour: 0.2,
        currency: "USD".into(),
        region: "westus2".into(),
        source: PriceSource::Entered,
    }
}

pub fn reservation_terms() -> Vec<ReservationTerm> {
    vec![
        ReservationTerm {
            years: 1,
            term_price_per_cu: 1050.0,
        },
        ReservationTerm {
            years: 3,
            term_price_per_cu: 3150.0,
        },
    ]
}

pub fn overage() -> OverageConfig {
    OverageConfig {
        enabled: true,
        threshold_cu_hours: Some(128.0),
    }
}

/// Six hours of 30-second windows that end in an interactive delay.
pub fn windows(now: DateTime<Utc>) -> Vec<Window> {
    const COUNT: i64 = 720;
    let end = now - Duration::seconds(30);
    (0..COUNT)
        .map(|i| {
            let t = i as f64 / COUNT as f64;
            let load = 0.55 + 0.25 * (t * 14.0).sin() + if t > 0.85 { 0.55 } else { 0.0 };
            let used_ms = load * UNITS * 30_000.0;
            Window {
                capacity_id: LARKSPUR.into(),
                capacity_name: "Larkspur F64".into(),
                sku: "F64".into(),
                start: end - Duration::seconds(30 * (COUNT - 1 - i)),
                units: UNITS,
                used_ms,
                interactive_ms: used_ms * 0.35,
                background_ms: used_ms * 0.65,
                delay_pct: if t > 0.9 { 118.0 } else { load * 80.0 },
                interactive_rejection_pct: load * 60.0,
                background_rejection_pct: 41.0,
                carried_ms: if t > 0.9 { 9.0e6 } else { 0.0 },
            }
        })
        .collect()
}

pub fn states(now: DateTime<Utc>) -> Vec<StateChange> {
    vec![StateChange {
        capacity_id: LARKSPUR.into(),
        at: now - Duration::minutes(36),
        state: "Overloaded".into(),
        reason: "InteractiveDelayAndSurgeProtectionActive".into(),
    }]
}

/// Seven days of usage.
pub fn usage(now: DateTime<Utc>) -> Vec<Usage> {
    let items = [
        (
            "Larkspur Sales [Dev]",
            "Sales",
            "SalesWarehouse",
            "Warehouse",
            212.0,
            Billing::Capacity,
        ),
        (
            "Larkspur Sales [Dev]",
            "Sales",
            "GoldLakehouse",
            "Lakehouse",
            148.0,
            Billing::Capacity,
        ),
        (
            "Larkspur Sales [Prod]",
            "Sales",
            "Sales",
            "SemanticModel",
            301.0,
            Billing::Capacity,
        ),
        (
            "Larkspur Finance",
            "Finance",
            "Month end",
            "Notebook",
            96.0,
            Billing::Capacity,
        ),
        (
            "Larkspur Realtime",
            "Operations",
            "ClickEvents",
            "Eventhouse",
            130.0,
            Billing::Capacity,
        ),
        (
            "Larkspur Finance",
            "Finance",
            "Forecast",
            "Notebook",
            22.0,
            Billing::OnDemand,
        ),
        (
            "Larkspur Realtime",
            "Operations",
            "Preview agent",
            "OperationsAgent",
            9.0,
            Billing::Unbilled,
        ),
    ];
    (1..=7)
        .flat_map(|back| {
            let date = (now - Duration::days(back)).date_naive();
            items
                .iter()
                .map(move |(ws, domain, item, kind, hours, billing)| Usage {
                    capacity_id: LARKSPUR.into(),
                    capacity_name: "Larkspur F64".into(),
                    workspace: (*ws).into(),
                    domain: (*domain).into(),
                    item: (*item).into(),
                    item_kind: (*kind).into(),
                    date: Some(date),
                    cu_seconds: hours * 3600.0 * (1.0 + 0.04 * back as f64),
                    billing: *billing,
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::health::{Stage, summarize};
    use super::*;

    #[test]
    fn the_sample_shows_a_delay_and_fits_its_capacity() {
        let now = Utc::now();
        let states = states(now)
            .into_iter()
            .map(|s| (s.capacity_id.clone(), s))
            .collect();
        let h = summarize(&windows(now), &states);
        assert_eq!(h[0].stage, Stage::InteractiveDelay);
        assert!(!h[0].is_stale(now) && !h[0].is_paused());
        let r = super::super::chargeback::chargeback(
            &usage(now),
            super::super::chargeback::GroupBy::Workspace,
            None,
        );
        assert!(r.used_pct(64).unwrap() < 100.0);
    }
}
