//! Fabric prices from the Azure Retail Prices API.
//!
//! The API is public. Its requests go through [`PublicFetch`], which has no
//! place for a token, and only to [`PRICES_HOST`].
//! <https://learn.microsoft.com/en-us/rest/api/cost-management/retail-prices/azure-retail-prices>

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::price::{CuPrice, PriceSource};
use crate::rest::{HttpReply, encode_path_segment, https_authority, json_str};

pub const PRICES_HOST: &str = "prices.azure.com";
const PRICES_URL: &str = "https://prices.azure.com/api/retail/prices";
/// A region has about 200 Fabric meters and a page holds up to 1,000.
const MAX_PAGES: usize = 10;
const HOURS_PER_YEAR: f64 = 8760.0;
/// Capacity meters that must carry the same price before it is taken as the
/// region's. In West Europe and Japan East one meter in a hundred
/// (Eventstream Custom Connector) has a price of its own.
const AGREEING_SHARE: f64 = 0.9;

const CAPACITY_PRODUCT: &str = "Fabric Capacity";
const CAPACITY_SUFFIX: &str = "Capacity Usage CU";
const ON_DEMAND_SUFFIX: &str = " OD On-Demand Usage CU";
const OVERAGE_METER: &str = "Capacity Overage Capacity Usage CU";
const ONELAKE_STORAGE_METER: &str = "OneLake Storage Hot Data Stored";
const MIRROR_STORAGE_METER: &str = "Storage Mirroring Data Stored";

/// Sends a GET without any credential.
#[async_trait::async_trait(?Send)]
pub trait PublicFetch {
    async fn get(&self, url: &str) -> Result<HttpReply, String>;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetailMeter {
    pub meter: String,
    pub product: String,
    pub price: f64,
    pub unit: String,
    /// Years of a reservation; its price covers the whole term for one CU.
    pub reservation_years: Option<u32>,
    pub effective: Option<DateTime<Utc>>,
}

/// Every Fabric meter of one region in one currency.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetailPrices {
    pub region: String,
    pub currency: String,
    pub fetched_at: DateTime<Utc>,
    pub meters: Vec<RetailMeter>,
}

/// One reservation term: the price of one capacity unit for all of it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReservationTerm {
    pub years: u32,
    pub term_price_per_cu: f64,
}

impl ReservationTerm {
    pub fn per_cu_hour(&self) -> f64 {
        self.term_price_per_cu / (f64::from(self.years) * HOURS_PER_YEAR)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PriceError {
    /// Not a region name or a three-letter currency code.
    BadInput(String),
    /// Azure lists no Fabric capacity price there.
    NoPrices {
        region: String,
    },
    /// The region's capacity meters disagree, so no price is guessed.
    Unclear {
        region: String,
    },
    Throttled {
        retry_after_secs: Option<u64>,
    },
    Failed(String),
}

impl std::fmt::Display for PriceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadInput(what) => write!(f, "`{what}` is not a region or currency code"),
            Self::NoPrices { region } => {
                write!(f, "Azure lists no Fabric capacity price for `{region}`")
            }
            Self::Unclear { region } => write!(
                f,
                "Azure lists several capacity prices for `{region}`; enter your price instead"
            ),
            Self::Throttled {
                retry_after_secs: Some(s),
            } => write!(f, "the Azure price list is busy; try again in {s} seconds"),
            Self::Throttled { .. } => f.write_str("the Azure price list is busy; try again later"),
            Self::Failed(e) => write!(f, "could not read the Azure price list: {e}"),
        }
    }
}

impl std::error::Error for PriceError {}

/// The first request for `region` (an Azure name such as `eastus2`) in
/// `currency` (ISO 4217).
pub fn prices_url(region: &str, currency: &str) -> Result<String, PriceError> {
    let region_ok = !region.is_empty()
        && region.len() <= 40
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !region_ok {
        return Err(PriceError::BadInput(region.to_string()));
    }
    if currency.len() != 3 || !currency.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(PriceError::BadInput(currency.to_string()));
    }
    let filter = format!("serviceName eq 'Microsoft Fabric' and armRegionName eq '{region}'");
    Ok(format!(
        "{PRICES_URL}?currencyCode=%27{currency}%27&%24filter={}",
        encode_path_segment(&filter)
    ))
}

fn is_prices_url(url: &str) -> bool {
    https_authority(url).is_some_and(|(host, _)| host.eq_ignore_ascii_case(PRICES_HOST))
}

/// The meters of one reply page and the next page's URL. An entry in
/// another currency or region fails the page: mixing them would misprice.
fn parse_page(
    body: &str,
    region: &str,
    currency: &str,
) -> Result<(Vec<RetailMeter>, Option<String>), PriceError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| PriceError::Failed(format!("the reply is not JSON: {e}")))?;
    let items = v
        .get("Items")
        .and_then(Value::as_array)
        .ok_or_else(|| PriceError::Failed("the reply has no price list".into()))?;
    let mut meters = Vec::with_capacity(items.len());
    for i in items {
        if json_str(i, "currencyCode").as_deref() != Some(currency)
            || json_str(i, "armRegionName").as_deref() != Some(region)
        {
            return Err(PriceError::Failed(
                "the reply mixes regions or currencies".into(),
            ));
        }
        let (Some(meter), Some(price)) = (
            json_str(i, "meterName"),
            i.get("retailPrice").and_then(Value::as_f64),
        ) else {
            continue;
        };
        if !price.is_finite() || price < 0.0 {
            continue;
        }
        let reservation_years = match json_str(i, "type").as_deref() {
            Some("Consumption") => None,
            Some("Reservation") => {
                let term = json_str(i, "reservationTerm").unwrap_or_default();
                match term
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<u32>().ok())
                {
                    Some(years) if years > 0 => Some(years),
                    _ => continue,
                }
            }
            _ => continue,
        };
        meters.push(RetailMeter {
            meter,
            product: json_str(i, "productName").unwrap_or_default(),
            price,
            unit: json_str(i, "unitOfMeasure").unwrap_or_default(),
            reservation_years,
            effective: json_str(i, "effectiveStartDate")
                .and_then(|d| DateTime::parse_from_rfc3339(&d).ok())
                .map(|d| d.with_timezone(&Utc)),
        });
    }
    let next = json_str(&v, "NextPageLink").filter(|u| !u.is_empty());
    Ok((meters, next))
}

/// Reads every Fabric price of a region.
pub async fn fetch_prices<F: PublicFetch + ?Sized>(
    fetch: &F,
    region: &str,
    currency: &str,
    now: DateTime<Utc>,
) -> Result<RetailPrices, PriceError> {
    let mut url = prices_url(region, currency)?;
    let mut meters = Vec::new();
    for _ in 0..MAX_PAGES {
        let reply = fetch.get(&url).await.map_err(PriceError::Failed)?;
        match reply.status {
            200 => {}
            429 | 503 => {
                return Err(PriceError::Throttled {
                    retry_after_secs: reply
                        .header("Retry-After")
                        .and_then(|s| s.trim().parse().ok()),
                });
            }
            status => return Err(PriceError::Failed(format!("HTTP {status}"))),
        }
        let (page, next) = parse_page(&reply.body, region, currency)?;
        meters.extend(page);
        match next {
            None => {
                let prices = RetailPrices {
                    region: region.to_string(),
                    currency: currency.to_string(),
                    fetched_at: now,
                    meters,
                };
                // A region without a usable capacity price is an error here,
                // not a surprise in every panel.
                prices.cu_price()?;
                return Ok(prices);
            }
            Some(next) if is_prices_url(&next) => url = next,
            Some(_) => {
                return Err(PriceError::Failed(
                    "the next page is on another host".into(),
                ));
            }
        }
    }
    Err(PriceError::Failed("the price list has no end".into()))
}

impl RetailPrices {
    fn capacity_meters(&self) -> impl Iterator<Item = &RetailMeter> {
        self.meters.iter().filter(|m| {
            m.reservation_years.is_none()
                && m.product == CAPACITY_PRODUCT
                && m.unit == "1 Hour"
                && m.meter.ends_with(CAPACITY_SUFFIX)
                && m.meter != OVERAGE_METER
        })
    }

    /// The pay-as-you-go price of one capacity unit for an hour: what nearly
    /// all of the region's capacity meters agree on.
    pub fn cu_price(&self) -> Result<CuPrice, PriceError> {
        let mut votes: BTreeMap<u64, usize> = BTreeMap::new();
        for m in self.capacity_meters() {
            *votes.entry(m.price.to_bits()).or_default() += 1;
        }
        let total: usize = votes.values().sum();
        let Some((bits, count)) = votes.into_iter().max_by_key(|(_, n)| *n) else {
            return Err(PriceError::NoPrices {
                region: self.region.clone(),
            });
        };
        let per_cu_hour = f64::from_bits(bits);
        if per_cu_hour <= 0.0 || (count as f64) < total as f64 * AGREEING_SHARE {
            return Err(PriceError::Unclear {
                region: self.region.clone(),
            });
        }
        Ok(CuPrice {
            per_cu_hour,
            currency: self.currency.clone(),
            region: self.region.clone(),
            source: PriceSource::RetailApi {
                fetched_at: self.fetched_at,
            },
        })
    }

    /// Capacity meters priced differently from [`Self::cu_price`]: usage on
    /// them costs more or less than the figures shown.
    pub fn odd_meters(&self) -> Vec<&RetailMeter> {
        let Ok(price) = self.cu_price() else {
            return Vec::new();
        };
        self.capacity_meters()
            .filter(|m| m.price != price.per_cu_hour)
            .collect()
    }

    /// The price of a consumption meter, when Azure lists exactly one.
    pub fn price_of(&self, meter: &str, unit: &str) -> Option<f64> {
        let mut found = self
            .meters
            .iter()
            .filter(|m| m.reservation_years.is_none() && m.meter == meter && m.unit == unit)
            .map(|m| m.price);
        let first = found.next()?;
        found.all(|p| p == first).then_some(first)
    }

    /// The on-demand rate of a workload per CU hour. Azure's rate already
    /// includes the workload's multiplier; it must not be applied again.
    pub fn on_demand_rate(&self, workload: &str) -> Option<f64> {
        self.price_of(&format!("{workload}{ON_DEMAND_SUFFIX}"), "1 Hour")
    }

    /// Per CU hour of capacity overage.
    pub fn overage_rate(&self) -> Option<f64> {
        self.price_of(OVERAGE_METER, "1 Hour")
    }

    /// Per GB and month of OneLake storage.
    pub fn onelake_storage(&self) -> Option<f64> {
        self.price_of(ONELAKE_STORAGE_METER, "1 GB/Month")
    }

    /// Per GB and month of mirrored storage over the free allowance.
    pub fn mirror_storage(&self) -> Option<f64> {
        self.price_of(MIRROR_STORAGE_METER, "1 GB/Month")
    }

    /// Reservation terms, shortest first. The API gives the price of the
    /// whole term although the unit says one hour, so a term whose hourly
    /// price is not a plausible discount is left out.
    pub fn reservations(&self) -> Vec<ReservationTerm> {
        let Ok(payg) = self.cu_price() else {
            return Vec::new();
        };
        let mut out: Vec<ReservationTerm> = Vec::new();
        for m in &self.meters {
            let Some(years) = m.reservation_years else {
                continue;
            };
            let term = ReservationTerm {
                years,
                term_price_per_cu: m.price,
            };
            let share = term.per_cu_hour() / payg.per_cu_hour;
            if (0.2..1.0).contains(&share) && out.iter().all(|t| t.years != years) {
                out.push(term);
            }
        }
        out.sort_by_key(|t| t.years);
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_support::{reply, reply_h, run};
    use std::cell::RefCell;

    fn item(meter: &str, product: &str, price: f64, unit: &str, term: Option<&str>) -> Value {
        let mut v = serde_json::json!({
            "currencyCode": "USD", "retailPrice": price, "armRegionName": "eastus2",
            "meterName": meter, "productName": product, "unitOfMeasure": unit,
            "type": if term.is_some() { "Reservation" } else { "Consumption" },
            "effectiveStartDate": "2026-10-01T00:00:00Z",
        });
        if let Some(t) = term {
            v["reservationTerm"] = t.into();
        }
        v
    }

    fn body(items: &[Value], next: Option<&str>) -> String {
        serde_json::json!({ "Items": items, "NextPageLink": next }).to_string()
    }

    /// The shape and prices East US 2 answered with on 2026-12-27.
    fn east_us_2() -> Vec<Value> {
        let mut items: Vec<Value> = (0..20)
            .map(|i| {
                item(
                    &format!("Workload {i} Capacity Usage CU"),
                    CAPACITY_PRODUCT,
                    0.18,
                    "1 Hour",
                    None,
                )
            })
            .collect();
        items.push(item(OVERAGE_METER, CAPACITY_PRODUCT, 0.54, "1 Hour", None));
        items.push(item(
            "Power BI OD On-Demand Usage CU",
            CAPACITY_PRODUCT,
            0.54,
            "1 Hour",
            None,
        ));
        items.push(item(
            MIRROR_STORAGE_METER,
            "OneLake",
            0.023,
            "1 GB/Month",
            None,
        ));
        for (term, price) in [("3 Years", 2814.0), ("1 Year", 938.0)] {
            items.push(item(
                "Fabric Capacity CU",
                "Fabric Capacity Reservation",
                price,
                "1 Hour",
                Some(term),
            ));
        }
        items
    }

    struct Pages(RefCell<Vec<HttpReply>>, RefCell<Vec<String>>);

    #[async_trait::async_trait(?Send)]
    impl PublicFetch for Pages {
        async fn get(&self, url: &str) -> Result<HttpReply, String> {
            self.1.borrow_mut().push(url.to_string());
            Ok(self.0.borrow_mut().remove(0))
        }
    }

    fn fetch(replies: Vec<HttpReply>) -> (Result<RetailPrices, PriceError>, Vec<String>) {
        let pages = Pages(RefCell::new(replies), RefCell::default());
        let out = run(fetch_prices(&pages, "eastus2", "USD", Utc::now()));
        (out, pages.1.into_inner())
    }

    #[test]
    fn reads_the_region_price_over_several_pages() {
        let all = east_us_2();
        let next = "https://prices.azure.com:443/api/retail/prices?$skip=1000";
        let (prices, urls) = fetch(vec![
            reply(200, &body(&all[..5], Some(next))),
            reply(200, &body(&all[5..], None)),
        ]);
        let prices = prices.unwrap();
        assert_eq!(prices.cu_price().unwrap().per_cu_hour, 0.18);
        assert_eq!(prices.overage_rate(), Some(0.54));
        assert_eq!(prices.on_demand_rate("Power BI"), Some(0.54));
        assert_eq!(prices.on_demand_rate("Eventhouse"), None);
        assert_eq!(prices.mirror_storage(), Some(0.023));
        assert!(urls[0].contains("currencyCode=%27USD%27"));
        assert!(urls[0].contains("armRegionName%20eq%20%27eastus2%27"));
        assert_eq!(urls[1], next);
    }

    #[test]
    fn a_reservation_price_covers_the_whole_term() {
        let (prices, _) = fetch(vec![reply(200, &body(&east_us_2(), None))]);
        let terms = prices.unwrap().reservations();
        assert_eq!(terms.iter().map(|t| t.years).collect::<Vec<_>>(), [1, 3]);
        assert!((terms[0].per_cu_hour() - 0.10708).abs() < 1e-4);
        assert!((terms[1].per_cu_hour() - terms[0].per_cu_hour()).abs() < 1e-9);
    }

    #[test]
    fn one_odd_meter_is_reported_and_a_split_is_refused() {
        let mut items = east_us_2();
        items.push(item(
            "Eventstream Custom Connector Capacity Usage CU",
            CAPACITY_PRODUCT,
            0.2574,
            "1 Hour",
            None,
        ));
        let (prices, _) = fetch(vec![reply(200, &body(&items, None))]);
        let prices = prices.unwrap();
        assert_eq!(prices.cu_price().unwrap().per_cu_hour, 0.18);
        assert_eq!(prices.odd_meters().len(), 1);
        for i in 0..10 {
            items.push(item(
                &format!("Other {i} Capacity Usage CU"),
                CAPACITY_PRODUCT,
                0.3,
                "1 Hour",
                None,
            ));
        }
        let (prices, _) = fetch(vec![reply(200, &body(&items, None))]);
        assert!(matches!(prices, Err(PriceError::Unclear { .. })));
    }

    #[test]
    fn wrong_currency_unknown_region_and_foreign_pages_are_refused() {
        let mut euro = east_us_2();
        euro[0]["currencyCode"] = "EUR".into();
        assert!(matches!(
            fetch(vec![reply(200, &body(&euro, None))]).0,
            Err(PriceError::Failed(_))
        ));
        assert!(matches!(
            fetch(vec![reply(200, &body(&[], None))]).0,
            Err(PriceError::NoPrices { .. })
        ));
        let (out, urls) = fetch(vec![reply(
            200,
            &body(&east_us_2(), Some("https://evil.test/api")),
        )]);
        assert!(matches!(out, Err(PriceError::Failed(_))));
        assert_eq!(urls.len(), 1);
        assert!(prices_url("east us", "USD").is_err());
        assert!(prices_url("eastus' or 1 eq 1", "USD").is_err());
        assert!(prices_url("eastus", "usd").is_err());
    }

    #[test]
    fn throttling_keeps_the_wait() {
        let (out, _) = fetch(vec![reply_h(429, &[("Retry-After", "12")], "")]);
        assert_eq!(
            out,
            Err(PriceError::Throttled {
                retry_after_secs: Some(12)
            })
        );
    }
}
