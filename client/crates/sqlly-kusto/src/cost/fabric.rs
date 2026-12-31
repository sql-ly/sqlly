//! The same data in a Microsoft Fabric eventhouse. Microsoft publishes no
//! exchange rate between engine cores and capacity units, so this prices
//! every capacity and leaves the choice of an equal one to the user.

use super::{Billing, Decimal, HOURS_PER_MONTH, PriceBook};

/// Capacity units of the F SKUs
/// (learn.microsoft.com/fabric/enterprise/licenses).
pub const FABRIC_SKUS: [u64; 13] = [
    2, 4, 8, 16, 32, 64, 128, 256, 512, 1_024, 2_048, 4_096, 8_192,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FabricInputs {
    pub stored_gb: Decimal,
    /// Hot data, billed as OneLake cache storage.
    pub hot_gb: Decimal,
    /// Hours the capacity runs in a month.
    pub hours: Decimal,
}

/// A month on one F SKU. `None` where a price is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FabricCost {
    pub units: u64,
    pub pay_as_you_go: Option<Decimal>,
    pub one_year: Option<Decimal>,
    pub three_years: Option<Decimal>,
}

/// Every F SKU with OneLake storage and cache included.
pub fn fabric_costs(inputs: &FabricInputs, book: &PriceBook) -> Vec<FabricCost> {
    let storage = || {
        let stored = book.onelake(false)?.times(inputs.stored_gb)?;
        stored.plus(book.onelake(true)?.times(inputs.hot_gb)?)
    };
    let storage = storage();
    let month = Decimal::whole(HOURS_PER_MONTH);
    let cost = |units: u64, billing| {
        let hours = match billing {
            Billing::PayAsYouGo => inputs.hours.min(month),
            _ => month,
        };
        book.fabric_cu_hour(billing)?
            .times(Decimal::whole(units))?
            .times(hours)?
            .plus(storage?)
    };
    FABRIC_SKUS
        .iter()
        .map(|&units| FabricCost {
            units,
            pay_as_you_go: cost(units, Billing::PayAsYouGo),
            one_year: cost(units, Billing::OneYear),
            three_years: cost(units, Billing::ThreeYears),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::prices::tests::{book, d};
    use super::*;

    #[test]
    fn prices_capacity_with_storage_and_keeps_unknown_terms_unknown() {
        let inputs = FabricInputs {
            stored_gb: d("1000"),
            hot_gb: d("100"),
            hours: d("730"),
        };
        let costs = fabric_costs(&inputs, &book());
        assert_eq!(costs.len(), FABRIC_SKUS.len());
        // 64 units for 730 hours at 0.18, 26 of storage and 20 of cache.
        let f64_sku = costs.iter().find(|c| c.units == 64).unwrap();
        assert_eq!(f64_sku.pay_as_you_go, Some(d("8455.6")));
        assert!(f64_sku.one_year < f64_sku.pay_as_you_go);
        assert_eq!(f64_sku.three_years, None);
        // Pausing helps pay as you go only.
        let half = FabricInputs {
            hours: d("365"),
            ..inputs
        };
        let halved = fabric_costs(&half, &book());
        assert_eq!(halved[5].pay_as_you_go, Some(d("4250.8")));
        assert_eq!(halved[5].one_year, f64_sku.one_year);
    }
}
