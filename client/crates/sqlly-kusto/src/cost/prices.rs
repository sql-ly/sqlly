//! Unit prices from the public Azure Retail Prices list
//! (learn.microsoft.com/rest/api/cost-management/retail-prices/azure-retail-prices).
//!
//! This builds the addresses and reads the answers; the caller sends them.
//! An address carries a region, a currency and fixed product filters, and
//! nothing about the user, the connection or the cluster. There is no
//! built-in price: without an answer or a typed price, the price is unknown.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::{Decimal, SKUS};

const ENDPOINT: &str = "https://prices.azure.com/api/retail/prices";
const HOURS_PER_YEAR: u64 = 8_760;

/// What the price list is asked for. Only a well-formed region and currency
/// can be held, so nothing else can reach the address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriceScope {
    region: String,
    currency: String,
}

impl PriceScope {
    /// `region` as Azure names it (`westeurope`), `currency` as three letters.
    pub fn new(region: &str, currency: &str) -> Option<Self> {
        let region = region.trim().to_ascii_lowercase();
        let currency = currency.trim().to_ascii_uppercase();
        let region_ok =
            (3..=40).contains(&region.len()) && region.bytes().all(|b| b.is_ascii_alphanumeric());
        let currency_ok = currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_uppercase());
        (region_ok && currency_ok).then_some(Self { region, currency })
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn currency(&self) -> &str {
        &self.currency
    }
}

/// How a VM or the service charge is paid for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Billing {
    #[default]
    PayAsYouGo,
    OneYear,
    ThreeYears,
}

impl Billing {
    pub const ALL: [Self; 3] = [Self::PayAsYouGo, Self::OneYear, Self::ThreeYears];

    fn years(self) -> Option<u64> {
        match self {
            Self::PayAsYouGo => None,
            Self::OneYear => Some(1),
            Self::ThreeYears => Some(3),
        }
    }
}

/// Every address to read for `scope`. Each answers with one page.
pub fn price_urls(scope: &PriceScope) -> Vec<String> {
    let mut vms: Vec<&str> = SKUS.iter().map(|s| s.vm).collect();
    vms.sort_unstable();
    vms.dedup();
    let mut filters = vec![
        "serviceName eq 'Azure Data Explorer'".to_string(),
        "serviceName eq 'Storage' and productName eq 'General Block Blob v2' and (skuName eq 'Hot LRS' or skuName eq 'Hot ZRS')".to_string(),
        "serviceName eq 'Bandwidth' and productName eq 'Rtn Preference: MGN' and meterName eq 'Standard Data Transfer Out'".to_string(),
        "serviceName eq 'Azure Monitor' and (contains(meterName,'Commitment Tier') or meterName eq 'Search Queries Scanned')".to_string(),
        "serviceName eq 'Log Analytics' and meterName eq 'Analytics Logs Data Ingestion'".to_string(),
        "serviceName eq 'Microsoft Fabric' and (armSkuName eq 'Eventhouse' or productName eq 'OneLake' or productName eq 'Fabric Capacity Reservation')".to_string(),
    ];
    for group in vms.chunks(8) {
        let names: Vec<String> = group
            .iter()
            .map(|vm| format!("armSkuName eq '{vm}'"))
            .collect();
        filters.push(format!(
            "serviceName eq 'Virtual Machines' and ({})",
            names.join(" or ")
        ));
    }
    filters
        .iter()
        .filter_map(|filter| {
            url::Url::parse_with_params(
                ENDPOINT,
                [
                    ("currencyCode", format!("'{}'", scope.currency)),
                    (
                        "$filter",
                        format!("armRegionName eq '{}' and {filter}", scope.region),
                    ),
                ],
            )
            .ok()
        })
        .map(String::from)
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    region: String,
    billing: Billing,
    product: String,
    sku: String,
    arm_sku: String,
    meter: String,
    price: Decimal,
    tier_from: Decimal,
}

/// One answer of the price list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PricePage {
    items: Vec<Item>,
    /// The list has more rows than it sent.
    pub more: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PriceError {
    #[error("the price list sent something that is not a price list")]
    Malformed,
    #[error("the price list answered in another currency")]
    OtherCurrency,
}

/// Read one answer. Rows this build does not understand are skipped; an
/// answer in another currency than asked is refused as a whole.
pub fn parse_page(json: &str, scope: &PriceScope) -> Result<PricePage, PriceError> {
    let page: serde_json::Value = serde_json::from_str(json).map_err(|_| PriceError::Malformed)?;
    let rows = page
        .get("Items")
        .and_then(|v| v.as_array())
        .ok_or(PriceError::Malformed)?;
    let mut items = Vec::new();
    for row in rows {
        let text = |name: &str| row.get(name).and_then(|v| v.as_str()).unwrap_or_default();
        // The number's own digits, so 0.019968 stays 0.019968.
        let number = |name: &str| {
            row.get(name)
                .and_then(|v| v.as_number())
                .and_then(|n| Decimal::parse(&n.to_string()))
        };
        if text("currencyCode") != scope.currency {
            return Err(PriceError::OtherCurrency);
        }
        let billing = match (text("type"), text("reservationTerm")) {
            ("Consumption", _) => Billing::PayAsYouGo,
            ("Reservation", "1 Year") => Billing::OneYear,
            ("Reservation", "3 Years") => Billing::ThreeYears,
            _ => continue,
        };
        let Some(price) = number("retailPrice") else {
            continue;
        };
        items.push(Item {
            region: text("armRegionName").to_string(),
            billing,
            product: text("productName").to_string(),
            sku: text("skuName").to_string(),
            arm_sku: text("armSkuName").to_string(),
            meter: text("meterName").to_string(),
            price,
            tier_from: number("tierMinimumUnits").unwrap_or_default(),
        });
    }
    Ok(PricePage {
        items,
        more: page
            .get("NextPageLink")
            .and_then(|v| v.as_str())
            .is_some_and(|link| !link.is_empty()),
    })
}

/// A price that falls as the quantity grows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tiered(Vec<(Decimal, Decimal)>);

impl Tiered {
    pub fn flat(price: Decimal) -> Self {
        Self(vec![(Decimal::ZERO, price)])
    }

    fn from_items<'a>(items: impl Iterator<Item = &'a Item>) -> Option<Self> {
        let mut steps: Vec<_> = items.map(|i| (i.tier_from, i.price)).collect();
        steps.sort_unstable();
        steps.dedup();
        // Two prices for one step, or none for the first unit: not readable.
        let sound = steps.first().is_some_and(|s| s.0.is_zero())
            && steps.windows(2).all(|w| w[0].0 != w[1].0);
        sound.then_some(Self(steps))
    }

    /// The price of the last unit of `quantity`.
    pub fn price_at(&self, quantity: Decimal) -> Decimal {
        self.0
            .iter()
            .rev()
            .find(|(from, _)| *from < quantity || from.is_zero())
            .map_or(Decimal::ZERO, |(_, price)| *price)
    }

    pub fn is_flat(&self) -> bool {
        self.0.len() == 1
    }

    /// The whole of `quantity`, each part at its own step's price.
    pub fn amount(&self, quantity: Decimal) -> Option<Decimal> {
        let mut sum = Decimal::ZERO;
        for (i, (from, price)) in self.0.iter().enumerate() {
            let upto = self
                .0
                .get(i + 1)
                .map_or(quantity, |(next, _)| quantity.min(*next));
            sum = sum.plus(upto.less(*from).times(*price)?)?;
        }
        Some(sum)
    }
}

/// The prices read for one region and currency, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriceBook {
    pub scope: PriceScope,
    pub fetched_at: DateTime<Utc>,
    /// Part of the list could not be read, so a missing price may exist.
    pub partial: bool,
    items: Vec<Item>,
}

impl PriceBook {
    pub fn new(
        scope: PriceScope,
        pages: Vec<PricePage>,
        partial: bool,
        fetched_at: DateTime<Utc>,
    ) -> Self {
        let partial = partial || pages.iter().any(|p| p.more);
        let items = pages
            .into_iter()
            .flat_map(|p| p.items)
            .filter(|i| i.region == scope.region)
            .collect();
        Self {
            scope,
            fetched_at,
            partial,
            items,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The single price among `items`; `None` when there is none or when
    /// they disagree, so an ambiguous list never picks a price by luck.
    fn only<'a>(items: impl Iterator<Item = &'a Item>) -> Option<Decimal> {
        let mut prices: Vec<Decimal> = items.map(|i| i.price).collect();
        prices.sort_unstable();
        prices.dedup();
        match prices[..] {
            [price] => Some(price),
            _ => None,
        }
    }

    /// One hour of a VM without a Windows licence, and without the spot and
    /// low-priority rates a cluster cannot use. A reservation is listed as
    /// the price of the whole term and is spread over its hours here.
    pub fn vm_hour(&self, vm: &str, billing: Billing) -> Option<Decimal> {
        let price = Self::only(self.items.iter().filter(|i| {
            i.arm_sku == vm
                && i.billing == billing
                && !i.product.contains("Windows")
                && !i.product.contains("CloudServices")
                && !i.sku.contains("Spot")
                && !i.sku.contains("Low Priority")
        }))?;
        per_hour(price, billing)
    }

    /// The service charge for one engine core for one hour.
    pub fn markup_hour(&self, billing: Billing) -> Option<Decimal> {
        let price = Self::only(self.items.iter().filter(|i| {
            i.arm_sku == "Azure_Data_Explorer_Engine_Cluster_Markup" && i.billing == billing
        }))?;
        per_hour(price, billing)
    }

    fn blob(&self, zone_redundant: bool, meter: &str) -> Option<Tiered> {
        let sku = if zone_redundant { "Hot ZRS" } else { "Hot LRS" };
        let meter = format!("{sku} {meter}");
        Tiered::from_items(
            self.items
                .iter()
                .filter(|i| i.product == "General Block Blob v2" && i.meter == meter),
        )
    }

    /// One gigabyte stored for a month.
    pub fn storage(&self, zone_redundant: bool) -> Option<Tiered> {
        self.blob(zone_redundant, "Data Stored")
    }

    /// Ten thousand write operations.
    pub fn operations(&self, zone_redundant: bool) -> Option<Tiered> {
        self.blob(zone_redundant, "Write Operations")
    }

    /// One gigabyte sent to the internet.
    pub fn egress(&self) -> Option<Tiered> {
        Tiered::from_items(
            self.items
                .iter()
                .filter(|i| i.meter == "Standard Data Transfer Out"),
        )
    }

    /// One Fabric capacity unit for an hour.
    pub fn fabric_cu_hour(&self, billing: Billing) -> Option<Decimal> {
        let price = Self::only(self.items.iter().filter(|i| {
            i.billing == billing
                && match billing {
                    Billing::PayAsYouGo => i.arm_sku == "Eventhouse",
                    _ => i.arm_sku == "Fabric_Capacity_CU_Hour",
                }
        }))?;
        per_hour(price, billing)
    }

    /// One gigabyte in OneLake for a month; `cache` for the premium tier
    /// that holds an eventhouse's hot data.
    pub fn onelake(&self, cache: bool) -> Option<Decimal> {
        let meter = if cache {
            "OneLake Cache Data Stored"
        } else {
            "OneLake Storage Hot Data Stored"
        };
        Self::only(self.items.iter().filter(|i| i.meter == meter))
    }

    /// One gigabyte ingested into Analytics tables, pay as you go, by the
    /// gigabytes of the month.
    pub fn logs_ingestion(&self) -> Option<Tiered> {
        Tiered::from_items(
            self.items
                .iter()
                .filter(|i| i.meter == "Analytics Logs Data Ingestion"),
        )
    }

    /// Commitment tiers as gigabytes a day and the price of a day.
    pub fn commitment_tiers(&self) -> BTreeMap<u64, Decimal> {
        self.items
            .iter()
            .filter_map(|i| {
                let size = i
                    .meter
                    .strip_suffix(" GB Commitment Tier Capacity Reservation")?;
                Some((size.parse().ok()?, i.price))
            })
            .collect()
    }

    /// One gigabyte scanned by a query over Basic or Auxiliary tables.
    pub fn logs_scan(&self) -> Option<Decimal> {
        Self::only(
            self.items
                .iter()
                .filter(|i| i.meter == "Search Queries Scanned"),
        )
    }
}

fn per_hour(price: Decimal, billing: Billing) -> Option<Decimal> {
    match billing.years() {
        None => Some(price),
        Some(years) => price.over(Decimal::whole(years * HOURS_PER_YEAR)),
    }
}

/// A price the user can type in place of the list's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ManualKey {
    EngineHour,
    DataManagementHour,
    MarkupCoreHour,
    PremiumDiskNodeMonth,
    StorageGbMonth,
    OperationsTenThousand,
    EgressGb,
}

impl ManualKey {
    pub const ALL: [Self; 7] = [
        Self::EngineHour,
        Self::DataManagementHour,
        Self::MarkupCoreHour,
        Self::PremiumDiskNodeMonth,
        Self::StorageGbMonth,
        Self::OperationsTenThousand,
        Self::EgressGb,
    ];
}

/// A price and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quote {
    pub price: Tiered,
    /// Typed by the user rather than read from the price list.
    pub typed: bool,
}

/// The prices an estimate may use: typed ones win over the list's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PriceSource {
    pub book: Option<PriceBook>,
    pub typed: BTreeMap<ManualKey, Decimal>,
}

impl PriceSource {
    pub(super) fn quote(
        &self,
        key: ManualKey,
        listed: impl FnOnce(&PriceBook) -> Option<Tiered>,
    ) -> Option<Quote> {
        if let Some(price) = self.typed.get(&key) {
            return Some(Quote {
                price: Tiered::flat(*price),
                typed: true,
            });
        }
        self.book.as_ref().and_then(listed).map(|price| Quote {
            price,
            typed: false,
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    type Row<'a> = (
        &'a str,
        &'a str,
        &'a str,
        &'a str,
        &'a str,
        &'a str,
        &'a str,
    );

    /// Rows as the list sent them for `eastus` on 2026-12-27: type, product,
    /// SKU, ARM SKU, meter, price, and either a tier start or a term.
    const ROWS: &[Row<'static>] = &[
        (
            "Consumption",
            "Virtual Machines Eadsv5 Series",
            "E8ads v5",
            "Standard_E8ads_v5",
            "E8ads v5",
            "0.524",
            "0.0",
        ),
        (
            "Consumption",
            "Virtual Machines Eadsv5 Series",
            "E8ads v5 Spot",
            "Standard_E8ads_v5",
            "E8ads v5 Spot",
            "0.110354",
            "0.0",
        ),
        (
            "Consumption",
            "Virtual Machines Eadsv5 Series Windows",
            "E8ads v5",
            "Standard_E8ads_v5",
            "E8ads v5",
            "0.892",
            "0.0",
        ),
        (
            "Consumption",
            "Eadsv5 Series CloudServices",
            "E8ads v5",
            "Standard_E8ads_v5",
            "E8ads v5",
            "0.892",
            "0.0",
        ),
        (
            "DevTestConsumption",
            "Virtual Machines Eadsv5 Series Windows",
            "E8ads v5",
            "Standard_E8ads_v5",
            "E8ads v5",
            "0.524",
            "0.0",
        ),
        (
            "Reservation",
            "Virtual Machines Eadsv5 Series",
            "E8ads v5",
            "Standard_E8ads_v5",
            "E8ads v5",
            "2708.0",
            "1 Year",
        ),
        (
            "Reservation",
            "Virtual Machines Eadsv5 Series",
            "E8ads v5",
            "Standard_E8ads_v5",
            "E8ads v5",
            "5233.0",
            "3 Years",
        ),
        (
            "Consumption",
            "Lasv3 Series Linux",
            "Standard_L8as_v3",
            "Standard_L8as_v3",
            "L8as v3",
            "0.624",
            "0.0",
        ),
        (
            "Consumption",
            "Azure Data Explorer",
            "Standard",
            "Azure_Data_Explorer_Engine_Cluster_Markup",
            "Standard Engine Cluster Markup",
            "0.11",
            "0.0",
        ),
        (
            "Consumption",
            "General Block Blob v2",
            "Hot LRS",
            "",
            "Hot LRS Data Stored",
            "0.0208",
            "0.0",
        ),
        (
            "Consumption",
            "General Block Blob v2",
            "Hot LRS",
            "",
            "Hot LRS Data Stored",
            "0.019968",
            "51200.0",
        ),
        (
            "Consumption",
            "General Block Blob v2",
            "Hot LRS",
            "",
            "Hot LRS Data Stored",
            "0.019136",
            "512000.0",
        ),
        (
            "Consumption",
            "General Block Blob v2",
            "Hot LRS",
            "",
            "Hot LRS Write Operations",
            "0.05",
            "0.0",
        ),
        (
            "Consumption",
            "Rtn Preference: MGN",
            "Standard",
            "",
            "Standard Data Transfer Out",
            "0.0",
            "0.0",
        ),
        (
            "Consumption",
            "Rtn Preference: MGN",
            "Standard",
            "",
            "Standard Data Transfer Out",
            "0.087",
            "100.0",
        ),
        (
            "Consumption",
            "Log Analytics",
            "Analytics Logs",
            "",
            "Analytics Logs Data Ingestion",
            "0.0",
            "0.0",
        ),
        (
            "Consumption",
            "Log Analytics",
            "Analytics Logs",
            "",
            "Analytics Logs Data Ingestion",
            "2.3",
            "5.0",
        ),
        (
            "Consumption",
            "Azure Monitor",
            "100 GB Commitment Tier",
            "",
            "100 GB Commitment Tier Capacity Reservation",
            "196.0",
            "0.0",
        ),
        (
            "Consumption",
            "Azure Monitor",
            "200 GB Commitment Tier",
            "",
            "200 GB Commitment Tier Capacity Reservation",
            "368.0",
            "0.0",
        ),
        (
            "Consumption",
            "Azure Monitor",
            "Search Queries",
            "",
            "Search Queries Scanned",
            "0.005",
            "0.0",
        ),
        (
            "Consumption",
            "Fabric Capacity",
            "Eventhouse Capacity Usage",
            "Eventhouse",
            "Eventhouse Capacity Usage CU",
            "0.18",
            "0.0",
        ),
        (
            "Reservation",
            "Fabric Capacity Reservation",
            "Fabric Capacity",
            "Fabric_Capacity_CU_Hour",
            "Fabric Capacity CU",
            "938.0",
            "1 Year",
        ),
        (
            "Consumption",
            "OneLake",
            "OneLake Storage Hot",
            "OneLake Storage",
            "OneLake Storage Hot Data Stored",
            "0.026",
            "0.0",
        ),
        (
            "Consumption",
            "OneLake",
            "OneLake Cache",
            "OneLake Cache",
            "OneLake Cache Data Stored",
            "0.2",
            "0.0",
        ),
    ];

    fn page_json(rows: &[Row<'_>], currency: &str, next: &str) -> String {
        let items: Vec<String> = rows
            .iter()
            .map(|(kind, product, sku, arm, meter, price, last)| {
                let (tier, term) = if last.contains("Year") {
                    ("0.0", format!(r#","reservationTerm":"{last}""#))
                } else {
                    (*last, String::new())
                };
                format!(
                    r#"{{"type":"{kind}","productName":"{product}","skuName":"{sku}","armSkuName":"{arm}","meterName":"{meter}","retailPrice":{price},"tierMinimumUnits":{tier},"armRegionName":"eastus","currencyCode":"{currency}"{term}}}"#
                )
            })
            .collect();
        format!(r#"{{"Items":[{}],"NextPageLink":{next}}}"#, items.join(","))
    }

    pub(in crate::cost) fn d(text: &str) -> Decimal {
        Decimal::parse(text).unwrap()
    }

    pub(in crate::cost) fn book() -> PriceBook {
        let scope = PriceScope::new("eastus", "USD").unwrap();
        let page = parse_page(&page_json(ROWS, "USD", "null"), &scope).unwrap();
        PriceBook::new(scope, vec![page], false, DateTime::UNIX_EPOCH)
    }

    #[test]
    fn an_address_carries_only_region_currency_and_product_filters() {
        for bad in [
            "",
            "east us",
            "eastus' or 1 eq 1",
            "mycluster.westus",
            "eastus&x=1",
        ] {
            assert_eq!(PriceScope::new(bad, "USD"), None, "{bad}");
        }
        assert_eq!(PriceScope::new("eastus", "US'"), None);
        let scope = PriceScope::new(" EastUS ", "eur").unwrap();
        let urls = price_urls(&scope);
        assert!(urls.len() >= 7);
        for text in urls {
            let url = url::Url::parse(&text).unwrap();
            assert_eq!(url.host_str(), Some("prices.azure.com"));
            assert_eq!(url.scheme(), "https");
            let query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
            assert_eq!(query.len(), 2);
            assert_eq!(query[0], ("currencyCode".into(), "'EUR'".into()));
            assert_eq!(query[1].0, "$filter");
            assert!(query[1].1.starts_with("armRegionName eq 'eastus' and "));
        }
    }

    #[test]
    fn picks_the_plain_vm_price_and_spreads_a_reservation_over_its_term() {
        let book = book();
        let vm = "Standard_E8ads_v5";
        assert_eq!(book.vm_hour(vm, Billing::PayAsYouGo), Some(d("0.524")));
        // 2708 for a year, not 2708 an hour as the unit column claims.
        assert_eq!(book.vm_hour(vm, Billing::OneYear), Some(d("0.309132420")));
        assert_eq!(
            book.vm_hour(vm, Billing::ThreeYears),
            Some(d("0.199124810"))
        );
        assert_eq!(
            book.vm_hour("Standard_L8as_v3", Billing::PayAsYouGo),
            Some(d("0.624"))
        );
    }

    #[test]
    fn a_price_that_is_not_listed_is_unknown_not_zero() {
        let book = book();
        assert_eq!(book.vm_hour("Standard_L8as_v3", Billing::OneYear), None);
        assert_eq!(book.vm_hour("Standard_D14_v2", Billing::PayAsYouGo), None);
        assert_eq!(book.markup_hour(Billing::OneYear), None);
        assert_eq!(book.storage(true), None);
        assert_eq!(book.fabric_cu_hour(Billing::ThreeYears), None);
    }

    #[test]
    fn two_different_prices_for_one_thing_are_unknown() {
        let scope = PriceScope::new("eastus", "USD").unwrap();
        let row = |price| {
            (
                "Consumption",
                "P",
                "S",
                "Standard_D13_v2",
                "M",
                price,
                "0.0",
            )
        };
        let json = page_json(&[row("1.0"), row("2.0")], "USD", "null");
        let page = parse_page(&json, &scope).unwrap();
        let book = PriceBook::new(scope, vec![page], false, DateTime::UNIX_EPOCH);
        assert_eq!(book.vm_hour("Standard_D13_v2", Billing::PayAsYouGo), None);
    }

    #[test]
    fn storage_is_charged_step_by_step() {
        let storage = book().storage(false).unwrap();
        assert_eq!(storage.amount(d("100")), Some(d("2.08")));
        // 51,200 at 0.0208 and 800 at 0.019968.
        assert_eq!(storage.amount(d("52000")), Some(d("1080.9344")));
        assert_eq!(storage.price_at(d("52000")), d("0.019968"));
        let egress = book().egress().unwrap();
        assert_eq!(egress.amount(d("100")), Some(Decimal::ZERO));
        assert_eq!(egress.amount(d("110")), Some(d("0.87")));
    }

    #[test]
    fn refuses_another_currency_and_reports_a_partial_list() {
        let scope = PriceScope::new("eastus", "EUR").unwrap();
        assert_eq!(
            parse_page(&page_json(ROWS, "USD", "null"), &scope),
            Err(PriceError::OtherCurrency)
        );
        assert_eq!(parse_page("<html>", &scope), Err(PriceError::Malformed));
        assert_eq!(parse_page("{}", &scope), Err(PriceError::Malformed));
        let page = parse_page(&page_json(ROWS, "EUR", r#""https://x""#), &scope).unwrap();
        assert!(PriceBook::new(scope, vec![page], false, DateTime::UNIX_EPOCH).partial);
    }

    #[test]
    fn a_typed_price_wins_and_says_so() {
        let mut source = PriceSource {
            book: Some(book()),
            typed: BTreeMap::new(),
        };
        let listed = |b: &PriceBook| b.storage(false);
        let quote = source.quote(ManualKey::StorageGbMonth, listed).unwrap();
        assert!(!quote.typed);
        source.typed.insert(ManualKey::StorageGbMonth, d("0.01"));
        let quote = source.quote(ManualKey::StorageGbMonth, listed).unwrap();
        assert!(quote.typed);
        assert_eq!(quote.price.amount(d("52000")), Some(d("520")));
        assert_eq!(
            PriceSource::default().quote(ManualKey::EgressGb, |b| b.egress()),
            None
        );
    }
}
