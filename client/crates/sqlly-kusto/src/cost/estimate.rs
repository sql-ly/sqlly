//! The monthly bill, line by line, as the Azure pricing calculator splits it
//! (learn.microsoft.com/azure/data-explorer/pricing-calculator).

use super::{Billing, Decimal, ManualKey, PriceBook, PriceSource, Sku, Tiered, nodes_for_cache};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inputs {
    pub engine: &'static Sku,
    pub engine_nodes: u64,
    /// The size of the data-management nodes. The service picks it and does
    /// not report it, so it is the user's to confirm.
    pub data_management: &'static Sku,
    pub data_management_nodes: u64,
    /// Hours the cluster runs in a month.
    pub hours: Decimal,
    pub vm_billing: Billing,
    pub markup_billing: Billing,
    pub gb_per_day: Decimal,
    /// Original size over stored size.
    pub compression: Decimal,
    /// `None` when all data is kept hot.
    pub hot_days: Option<Decimal>,
    /// `None` when data is never deleted.
    pub retention_days: Option<Decimal>,
    pub zone_redundant: bool,
    /// Storage operations a month, in ten thousands.
    pub operations: Decimal,
    pub egress_gb: Decimal,
    /// One node, no SLA and no service charge.
    pub dev_test: bool,
}

impl Inputs {
    /// Gigabytes the persistent store holds once retention has filled; `None`
    /// without a limit, because it then never stops growing.
    pub fn stored_gb(&self) -> Option<Decimal> {
        self.gb_per_day
            .times(self.retention_days?)?
            .over(self.compression)
    }

    /// Gigabytes the hot window covers. Data cannot stay hot past retention.
    pub fn hot_gb(&self) -> Option<Decimal> {
        let days = match (self.hot_days, self.retention_days) {
            (Some(hot), Some(kept)) => hot.min(kept),
            (hot, kept) => hot.or(kept)?,
        };
        self.gb_per_day.times(days)?.over(self.compression)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Engine,
    DataManagement,
    PremiumDisk,
    Markup,
    Storage,
    Operations,
    Egress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineUnit {
    NodeHours,
    CoreHours,
    NodeMonths,
    GbMonths,
    TenThousand,
    Gb,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub kind: LineKind,
    /// `None` when an input leaves it undefined (a compression of zero).
    pub quantity: Option<Decimal>,
    pub unit: LineUnit,
    pub price: Option<Tiered>,
    /// The price was typed by the user.
    pub typed: bool,
    pub amount: Option<Decimal>,
}

/// A sum that says what it lacks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Total {
    /// The known part.
    pub known: Decimal,
    /// What is not in it. Empty means the total is complete.
    pub missing: Vec<LineKind>,
}

impl Total {
    /// The figure, only when nothing is missing from it.
    pub fn complete(&self) -> Option<Decimal> {
        self.missing.is_empty().then_some(self.known)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Estimate {
    pub lines: Vec<Line>,
}

impl Estimate {
    fn sum(&self, keep: impl Fn(LineKind) -> bool) -> Total {
        let mut total = Total::default();
        for line in self.lines.iter().filter(|l| keep(l.kind)) {
            match line.amount.and_then(|a| total.known.plus(a)) {
                Some(sum) => total.known = sum,
                None => total.missing.push(line.kind),
            }
        }
        total
    }

    pub fn total(&self) -> Total {
        self.sum(|_| true)
    }

    /// What stops when the cluster stops.
    pub fn compute(&self) -> Total {
        self.sum(|kind| {
            matches!(
                kind,
                LineKind::Engine
                    | LineKind::DataManagement
                    | LineKind::PremiumDisk
                    | LineKind::Markup
            )
        })
    }

    /// What keeps costing while the cluster is stopped.
    pub fn storage(&self) -> Total {
        self.sum(|kind| matches!(kind, LineKind::Storage | LineKind::Operations))
    }
}

fn line(
    prices: &PriceSource,
    kind: LineKind,
    unit: LineUnit,
    quantity: Option<Decimal>,
    key: ManualKey,
    listed: impl FnOnce(&PriceBook) -> Option<Tiered>,
) -> Line {
    let quote = prices.quote(key, listed);
    // Nothing used costs nothing, whatever the price is.
    let amount = match quantity {
        Some(q) if q.is_zero() => Some(Decimal::ZERO),
        Some(q) => quote.as_ref().and_then(|quote| quote.price.amount(q)),
        None => None,
    };
    Line {
        kind,
        quantity,
        unit,
        typed: quote.as_ref().is_some_and(|q| q.typed),
        price: quote.map(|q| q.price),
        amount,
    }
}

/// Price `inputs`. A reservation is paid for every hour of the month whether
/// the cluster runs or not, so its lines ignore the running hours.
pub fn estimate(inputs: &Inputs, prices: &PriceSource) -> Estimate {
    let month = Decimal::whole(super::HOURS_PER_MONTH);
    let hours = |billing| match billing {
        Billing::PayAsYouGo => inputs.hours.min(month),
        Billing::OneYear | Billing::ThreeYears => month,
    };
    let count = |n: u64, billing| Decimal::whole(n).times(hours(billing));
    let vm_billing = inputs.vm_billing;
    let vm = |name: &'static str| {
        move |book: &PriceBook| book.vm_hour(name, vm_billing).map(Tiered::flat)
    };
    let mut lines = vec![
        line(
            prices,
            LineKind::Engine,
            LineUnit::NodeHours,
            count(inputs.engine_nodes, inputs.vm_billing),
            ManualKey::EngineHour,
            vm(inputs.engine.vm),
        ),
        line(
            prices,
            LineKind::DataManagement,
            LineUnit::NodeHours,
            count(inputs.data_management_nodes, inputs.vm_billing),
            ManualKey::DataManagementHour,
            vm(inputs.data_management.vm),
        ),
    ];
    if inputs.engine.premium_disk {
        lines.push(line(
            prices,
            LineKind::PremiumDisk,
            LineUnit::NodeMonths,
            Some(Decimal::whole(inputs.engine_nodes)),
            ManualKey::PremiumDiskNodeMonth,
            // Which disks a node gets is not published.
            |_| None,
        ));
    }
    if !inputs.dev_test {
        lines.push(line(
            prices,
            LineKind::Markup,
            LineUnit::CoreHours,
            inputs
                .engine_nodes
                .checked_mul(inputs.engine.cores)
                .and_then(|cores| count(cores, inputs.markup_billing)),
            ManualKey::MarkupCoreHour,
            |book| book.markup_hour(inputs.markup_billing).map(Tiered::flat),
        ));
    }
    lines.extend([
        line(
            prices,
            LineKind::Storage,
            LineUnit::GbMonths,
            inputs.stored_gb(),
            ManualKey::StorageGbMonth,
            |book| book.storage(inputs.zone_redundant),
        ),
        line(
            prices,
            LineKind::Operations,
            LineUnit::TenThousand,
            Some(inputs.operations),
            ManualKey::OperationsTenThousand,
            |book| book.operations(inputs.zone_redundant),
        ),
        line(
            prices,
            LineKind::Egress,
            LineUnit::Gb,
            Some(inputs.egress_gb),
            ManualKey::EgressGb,
            PriceBook::egress,
        ),
    ]);
    Estimate { lines }
}

/// One engine node for a month without a stop, its service charge and disk
/// included.
pub fn node_month(inputs: &Inputs, prices: &PriceSource) -> Option<Decimal> {
    let one = Inputs {
        engine_nodes: 1,
        data_management_nodes: 0,
        hours: Decimal::whole(super::HOURS_PER_MONTH),
        ..inputs.clone()
    };
    estimate(&one, prices).compute().complete()
}

/// One size that could run the cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkuOption {
    pub sku: &'static Sku,
    /// `None` when the size's cache is not published.
    pub nodes: Option<u64>,
    /// The engine for a month, by [`Billing::ALL`].
    pub month: [Option<Decimal>; 3],
}

/// Every size with the nodes it needs to hold `hot_gb` and `cores`, the
/// cheapest first and the unknown last.
pub fn sku_options(
    hot_gb: Decimal,
    cores: u64,
    inputs: &Inputs,
    prices: &PriceSource,
) -> Vec<SkuOption> {
    // Prices typed for the chosen size do not hold for the others.
    let mut prices = prices.clone();
    prices.typed.remove(&ManualKey::EngineHour);
    prices.typed.remove(&ManualKey::PremiumDiskNodeMonth);
    let mut options: Vec<SkuOption> = super::SKUS
        .iter()
        .map(|sku| {
            let nodes =
                nodes_for_cache(hot_gb, sku).map(|nodes| nodes.max(cores.div_ceil(sku.cores)));
            let month = Billing::ALL.map(|vm_billing| {
                let one = Inputs {
                    engine: sku,
                    vm_billing,
                    dev_test: false,
                    ..inputs.clone()
                };
                node_month(&one, &prices)?.times(Decimal::whole(nodes?))
            });
            SkuOption { sku, nodes, month }
        })
        .collect();
    options.sort_by_key(|o| (o.month[0].is_none(), o.month[0], o.sku.name));
    options
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::prices::tests::{book, d};
    use super::super::sku;
    use super::*;

    pub(in crate::cost) fn inputs() -> Inputs {
        Inputs {
            engine: sku("Standard_E8ads_v5").unwrap(),
            engine_nodes: 2,
            data_management: sku("Standard_E8ads_v5").unwrap(),
            data_management_nodes: 2,
            hours: d("730"),
            vm_billing: Billing::PayAsYouGo,
            markup_billing: Billing::PayAsYouGo,
            gb_per_day: d("100"),
            compression: d("10"),
            hot_days: Some(d("7")),
            retention_days: Some(d("30")),
            zone_redundant: false,
            operations: Decimal::ZERO,
            egress_gb: Decimal::ZERO,
            dev_test: false,
        }
    }

    pub(in crate::cost) fn listed() -> PriceSource {
        PriceSource {
            book: Some(book()),
            ..Default::default()
        }
    }

    fn amount(e: &Estimate, kind: LineKind) -> Option<Decimal> {
        e.lines
            .iter()
            .find(|l| l.kind == kind)
            .and_then(|l| l.amount)
    }

    #[test]
    fn adds_up_like_the_calculator() {
        let e = estimate(&inputs(), &listed());
        assert_eq!(amount(&e, LineKind::Engine), Some(d("765.04")));
        assert_eq!(amount(&e, LineKind::DataManagement), Some(d("765.04")));
        // 2 nodes of 8 cores for 730 hours at 0.11.
        assert_eq!(amount(&e, LineKind::Markup), Some(d("1284.8")));
        // 100 GB a day for 30 days, ten to one.
        assert_eq!(amount(&e, LineKind::Storage), Some(d("6.24")));
        assert_eq!(e.total().complete(), Some(d("2821.12")));
        assert_eq!(e.compute().known, d("2814.88"));
        assert_eq!(inputs().hot_gb(), Some(d("70")));
    }

    #[test]
    fn without_prices_the_total_is_incomplete_not_zero() {
        let e = estimate(&inputs(), &PriceSource::default());
        let total = e.total();
        assert_eq!(total.complete(), None);
        assert_eq!(
            total.missing,
            [
                LineKind::Engine,
                LineKind::DataManagement,
                LineKind::Markup,
                LineKind::Storage
            ]
        );
    }

    #[test]
    fn one_missing_price_marks_the_total() {
        let mut i = inputs();
        i.engine = sku("Standard_D14_v2").unwrap();
        let total = estimate(&i, &listed()).total();
        assert_eq!(total.missing, [LineKind::Engine]);
        assert!(!total.known.is_zero());
        assert_eq!(total.complete(), None);
    }

    #[test]
    fn a_premium_disk_is_a_cost_nobody_may_miss() {
        let mut i = inputs();
        i.engine = sku("Standard_E8as_v5+1TB_PS").unwrap();
        let mut prices = listed();
        prices.typed.insert(ManualKey::EngineHour, d("0.5"));
        assert_eq!(
            estimate(&i, &prices).total().missing,
            [LineKind::PremiumDisk]
        );
        prices
            .typed
            .insert(ManualKey::PremiumDiskNodeMonth, d("120"));
        let e = estimate(&i, &prices);
        assert_eq!(amount(&e, LineKind::PremiumDisk), Some(d("240")));
        assert!(e.total().complete().is_some());
    }

    #[test]
    fn dev_test_has_no_service_charge_and_stopping_cannot_stop_a_reservation() {
        let mut i = inputs();
        i.dev_test = true;
        assert_eq!(amount(&estimate(&i, &listed()), LineKind::Markup), None);
        assert!(estimate(&i, &listed()).total().complete().is_some());
        let mut i = inputs();
        i.hours = d("100");
        i.vm_billing = Billing::OneYear;
        let e = estimate(&i, &listed());
        assert_eq!(e.lines[0].quantity, Some(d("1460")));
        assert_eq!(amount(&e, LineKind::Markup), Some(d("176")));
    }

    #[test]
    fn data_that_is_never_deleted_has_no_final_price() {
        let mut i = inputs();
        i.retention_days = None;
        let total = estimate(&i, &listed()).total();
        assert_eq!(total.missing, [LineKind::Storage]);
        assert_eq!(total.complete(), None);
        // The hot window alone still limits what is hot.
        assert_eq!(i.hot_gb(), Some(d("70")));
        i.hot_days = None;
        assert_eq!(i.hot_gb(), None);
        i.retention_days = Some(d("30"));
        assert_eq!(i.hot_gb(), Some(d("300")));
    }

    #[test]
    fn a_compression_of_zero_is_unknown_storage() {
        let mut i = inputs();
        i.compression = Decimal::ZERO;
        assert_eq!(estimate(&i, &listed()).total().missing, [LineKind::Storage]);
    }

    #[test]
    fn sizes_hold_the_hot_data_and_the_cores_and_rank_unknown_last() {
        let mut prices = listed();
        // Typed for the chosen size only; it must not make the others cheap.
        prices.typed.insert(ManualKey::EngineHour, d("0.001"));
        let options = sku_options(d("3000"), 32, &inputs(), &prices);
        let find = |name: &str| options.iter().find(|o| o.sku.name == name).unwrap();
        let storage = find("Standard_L8as_v3");
        // Two nodes hold 3,000 GB, four give 32 cores.
        assert_eq!(storage.nodes, Some(4));
        // 4 nodes, 730 hours, 0.624 for the VM and 0.88 for its 8 cores.
        assert_eq!(storage.month[0], Some(d("4391.68")));
        assert_eq!(storage.month[1], None);
        assert_eq!(find("Standard_E8ads_v5").nodes, Some(12));
        assert_eq!(find("Standard_E8as_v5+1TB_PS").nodes, None);
        assert_eq!(options[0].sku.name, "Standard_L8as_v3");
        assert!(options.last().unwrap().month[0].is_none());
    }
}
