//! What a capacity costs, what a reservation saves and what a pause is
//! worth.

use serde::Serialize;

use super::facts;
use super::price::CuPrice;
use super::retail::ReservationTerm;
use crate::capacity_metrics::HOURS_PER_MONTH;

/// List price of a capacity of `units` that runs all month (730 hours).
pub fn monthly(price: &CuPrice, units: u32) -> f64 {
    price.per_cu_hour * f64::from(units) * HOURS_PER_MONTH
}

/// One way to pay for the same capacity.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ReservationOption {
    pub years: u32,
    /// Average month of the reservation, whether it is used or not.
    pub per_month: f64,
    /// The whole commitment.
    pub commitment: f64,
    /// Pay-as-you-go cost of the hours the capacity runs, less `per_month`.
    /// Negative when the reservation costs more.
    pub saving_per_month: f64,
    /// Hours a month the capacity must run for the reservation to pay off.
    pub break_even_hours: f64,
}

/// Compares reservations with pay-as-you-go for a capacity of `units` that
/// runs `hours_per_month`. A reservation is paid for every hour, used or not.
pub fn reservations(
    price: &CuPrice,
    terms: &[ReservationTerm],
    units: u32,
    hours_per_month: f64,
) -> Vec<ReservationOption> {
    if price.per_cu_hour <= 0.0 || units == 0 {
        return Vec::new();
    }
    let hours = hours_per_month.clamp(0.0, HOURS_PER_MONTH);
    let units = f64::from(units);
    terms
        .iter()
        .map(|t| {
            let per_month = t.per_cu_hour() * units * HOURS_PER_MONTH;
            ReservationOption {
                years: t.years,
                per_month,
                commitment: t.term_price_per_cu * units,
                saving_per_month: price.per_cu_hour * units * hours - per_month,
                break_even_hours: HOURS_PER_MONTH * t.per_cu_hour() / price.per_cu_hour,
            }
        })
        .collect()
}

/// Usage already committed to a capacity, which a pause bills at once.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Committed {
    /// CU hours smoothed into the next 24 hours.
    pub smoothed_cu_hours: f64,
    /// CU hours of overage carried forward. Microsoft does not say whether
    /// the smoothed figure already holds them, so the two give a range.
    pub carried_cu_hours: f64,
}

impl Committed {
    pub fn from_window(w: &super::health::Window) -> Self {
        Self {
            smoothed_cu_hours: w.background_rejection_pct.max(0.0) / 100.0
                * facts::BACKGROUND_REJECTION_WINDOW_HOURS.value
                * w.units,
            carried_cu_hours: w.carried_ms.max(0.0) / 3_600_000.0,
        }
    }
}

/// What pausing for some hours does to the bill, compute only. Storage is
/// billed either way.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PauseEstimate {
    /// Pay-as-you-go cost of the paused hours that is not charged.
    pub avoided: f64,
    /// Committed usage billed when the pause starts. `None` when the
    /// capacity's events are not available: the charge exists, its size is
    /// unknown.
    pub charged: Option<(f64, f64)>,
    /// Hours the pause must last before it saves anything, at the higher
    /// charge. `None` when unknown, or when it can never save.
    pub break_even_hours: Option<f64>,
}

impl PauseEstimate {
    /// Saving at the higher and at the lower charge. Negative means the
    /// pause costs money.
    pub fn net(&self) -> Option<(f64, f64)> {
        self.charged
            .map(|(low, high)| (self.avoided - high, self.avoided - low))
    }
}

/// `reserved_units` stay paid for during a pause: only the units above the
/// reservation stop costing money.
pub fn pause(
    price: &CuPrice,
    units: u32,
    reserved_units: u32,
    hours: f64,
    committed: Option<Committed>,
) -> PauseEstimate {
    let per_hour = price.per_cu_hour * f64::from(units.saturating_sub(reserved_units));
    let charged = committed.map(|c| {
        let low = c.smoothed_cu_hours * price.per_cu_hour;
        (low, low + c.carried_cu_hours * price.per_cu_hour)
    });
    PauseEstimate {
        avoided: per_hour * hours.max(0.0),
        charged,
        break_even_hours: charged
            .filter(|_| per_hour > 0.0)
            .map(|(_, high)| high / per_hour),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::price::PriceSource;
    use super::*;

    pub(crate) fn price(per_cu_hour: f64) -> CuPrice {
        CuPrice {
            per_cu_hour,
            currency: "USD".into(),
            region: "eastus2".into(),
            source: PriceSource::Entered,
        }
    }

    const ONE_YEAR: ReservationTerm = ReservationTerm {
        years: 1,
        term_price_per_cu: 938.0,
    };

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn a_month_is_730_hours_of_every_unit() {
        assert!(near(monthly(&price(0.18), 64), 8409.6));
        assert_eq!(monthly(&price(0.18), 0), 0.0);
    }

    #[test]
    fn a_reservation_pays_off_only_above_its_break_even_hours() {
        let all = &reservations(&price(0.18), &[ONE_YEAR], 64, 730.0)[0];
        assert!(near(all.commitment, 60_032.0));
        assert!(near(all.per_month, 60_032.0 / 12.0));
        assert!(near(all.saving_per_month, 8409.6 - 60_032.0 / 12.0));
        assert!((434.0..435.0).contains(&all.break_even_hours));
        let half = &reservations(&price(0.18), &[ONE_YEAR], 64, 365.0)[0];
        assert!(half.saving_per_month < 0.0);
        let even = &reservations(&price(0.18), &[ONE_YEAR], 64, all.break_even_hours)[0];
        assert!(near(even.saving_per_month, 0.0));
    }

    #[test]
    fn a_short_pause_of_a_busy_capacity_costs_money() {
        // Half of the next 24 hours of an F64 is 768 CU hours.
        let committed = Committed {
            smoothed_cu_hours: 768.0,
            carried_cu_hours: 64.0,
        };
        let p = pause(&price(0.18), 64, 0, 8.0, Some(committed));
        assert!(near(p.avoided, 92.16));
        let (low, high) = p.charged.unwrap();
        assert!(near(low, 138.24) && near(high, 149.76));
        assert!(near(p.break_even_hours.unwrap(), 13.0));
        let (worst, best) = p.net().unwrap();
        assert!(worst < best && best < 0.0);
    }

    #[test]
    fn a_reserved_capacity_saves_nothing_by_pausing() {
        let committed = Committed {
            smoothed_cu_hours: 1.0,
            carried_cu_hours: 0.0,
        };
        let p = pause(&price(0.18), 64, 64, 100.0, Some(committed));
        assert_eq!((p.avoided, p.break_even_hours), (0.0, None));
        assert!(p.net().unwrap().1 < 0.0);
    }

    #[test]
    fn without_events_the_charge_is_unknown_not_zero() {
        let p = pause(&price(0.18), 64, 0, 8.0, None);
        assert_eq!((p.charged, p.net(), p.break_even_hours), (None, None, None));
    }
}
