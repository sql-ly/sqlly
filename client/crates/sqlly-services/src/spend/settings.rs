//! Prices, caps and budgets per connection, as the user set them.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::decimal::{Decimal, Money};

/// What a price is per.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// 2^40 bytes billed.
    Tib,
    Credit,
    Dbu,
}

impl Unit {
    /// The vendor's own name for it, never translated.
    pub fn name(self) -> &'static str {
        match self {
            Self::Tib => "TiB",
            Self::Credit => "credit",
            Self::Dbu => "DBU",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PriceOrigin {
    /// Typed by the user.
    Entered { on: NaiveDate },
    /// The price field of the connection's own settings.
    ConnectionSettings,
    /// Read from the account's own records.
    Account {
        source: String,
        read_at: DateTime<Utc>,
    },
    /// The vendor's public price on a date. Not what the account may pay.
    ListPrice { url: String, on: NaiveDate },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    pub per: Unit,
    pub amount: Decimal,
    /// ISO 4217 code.
    pub currency: String,
    pub region: Option<String>,
    pub origin: PriceOrigin,
}

/// Google's on-demand page, read on the date below.
const BIGQUERY_PRICE_URL: &str = "https://cloud.google.com/bigquery/pricing";

/// Three ASCII letters, upper case.
pub fn currency_code(text: &str) -> Option<String> {
    let code = text.trim().to_ascii_uppercase();
    (code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase())).then_some(code)
}

impl Price {
    pub fn entered(
        per: Unit,
        amount: Decimal,
        currency: String,
        region: Option<String>,
        on: NaiveDate,
    ) -> Self {
        Self {
            per,
            amount,
            currency,
            region,
            origin: PriceOrigin::Entered { on },
        }
    }

    pub(super) fn from_connection_cents(cents: u32, region: Option<String>) -> Option<Self> {
        Some(Self {
            per: Unit::Tib,
            amount: Decimal::whole(u64::from(cents)).share(1, 100)?,
            // The field is labelled in US dollars.
            currency: "USD".to_string(),
            region,
            origin: PriceOrigin::ConnectionSettings,
        })
    }

    /// The published on-demand price for the US multi-region. Other regions
    /// have none here: the user types it.
    pub fn bigquery_list(location: &str) -> Option<Self> {
        if !location.trim().eq_ignore_ascii_case("US") {
            return None;
        }
        Some(Self {
            per: Unit::Tib,
            amount: Decimal::parse("6.25")?,
            currency: "USD".to_string(),
            region: Some("US".to_string()),
            origin: PriceOrigin::ListPrice {
                url: BIGQUERY_PRICE_URL.to_string(),
                on: NaiveDate::from_ymd_opt(2026, 12, 27)?,
            },
        })
    }

    pub fn for_quantity(&self, quantity: Decimal) -> Option<Money> {
        Some(self.money(self.amount.times(quantity)?))
    }

    pub fn for_bytes(&self, bytes: u64) -> Option<Money> {
        if self.per != Unit::Tib {
            return None;
        }
        Some(self.money(self.amount.for_bytes(bytes)?))
    }

    fn money(&self, amount: Decimal) -> Money {
        Money {
            amount,
            currency: self.currency.clone(),
        }
    }
}

/// What happens to a run over a cap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverCap {
    #[default]
    Ask,
    Block,
}

/// What happens to a run whose cost cannot be known beforehand.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoEstimate {
    #[default]
    Run,
    Ask,
}

/// A calendar-month budget (UTC), in the price's currency.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    pub month: Decimal,
    /// Percentages that raise an alert.
    pub alert_at: Vec<u64>,
}

pub const DEFAULT_ALERTS: [u64; 3] = [50, 80, 100];
pub const DEFAULT_SAMPLE_PERCENT: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpendRules {
    pub price: Option<Price>,
    /// BigQuery capacity pricing: slots are paid for, not bytes, so no run
    /// has a price of its own.
    pub pays_for_slots: bool,
    /// Caps are in the price's currency.
    pub query_cap: Option<Decimal>,
    pub day_cap: Option<Decimal>,
    pub over_cap: OverCap,
    pub no_estimate: NoEstimate,
    pub sample_percent: u32,
    pub budget: Option<Budget>,
}

impl Default for SpendRules {
    fn default() -> Self {
        Self {
            price: None,
            pays_for_slots: false,
            query_cap: None,
            day_cap: None,
            over_cap: OverCap::default(),
            no_estimate: NoEstimate::default(),
            sample_percent: DEFAULT_SAMPLE_PERCENT,
            budget: None,
        }
    }
}

impl SpendRules {
    /// Whether a run has to be checked at all.
    pub fn guards(&self) -> bool {
        self.query_cap.is_some() || self.day_cap.is_some() || self.no_estimate == NoEstimate::Ask
    }

    /// Whether a run over the cap per query must not start at all.
    pub fn blocks_queries(&self) -> bool {
        self.over_cap == OverCap::Block && !self.pays_for_slots && self.query_cap.is_some()
    }

    /// The most bytes one query may bill under a blocking cap, for BigQuery
    /// to enforce itself. `None` when the price is missing or not per TiB.
    pub fn blocking_bytes(&self) -> Option<u64> {
        if !self.blocks_queries() {
            return None;
        }
        let cap = self.query_cap?;
        let price = self.price.as_ref().filter(|p| p.per == Unit::Tib)?;
        price.amount.bytes_for(cap)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendBook {
    #[serde(default)]
    connections: BTreeMap<Uuid, SpendRules>,
}

const FILE: &str = "settings.json";

impl SpendBook {
    pub fn load() -> std::io::Result<Self> {
        Self::load_from(&super::data_dir())
    }

    /// A missing file is an empty book. A file that cannot be read is an
    /// error, so caps never vanish quietly.
    pub fn load_from(dir: &Path) -> std::io::Result<Self> {
        match std::fs::read(dir.join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Change one connection's rules on top of what is on disk now.
    pub fn update(connection: Uuid, rules: SpendRules) -> std::io::Result<()> {
        Self::update_in(&super::data_dir(), connection, rules)
    }

    pub fn update_in(dir: &Path, connection: Uuid, rules: SpendRules) -> std::io::Result<()> {
        Self::change_in(dir, connection, |known| *known = rules)
    }

    /// Change part of one connection's rules, whatever another SQLly saved in
    /// the meantime.
    pub fn change_in(
        dir: &Path,
        connection: Uuid,
        change: impl FnOnce(&mut SpendRules),
    ) -> std::io::Result<()> {
        super::locked(dir, || {
            let mut book = Self::load_from(dir)?;
            change(book.connections.entry(connection).or_default());
            crate::lance_util::write_json_atomic(&dir.join(FILE), &book)
        })
    }

    pub fn rules(&self, connection: Uuid) -> SpendRules {
        self.connections
            .get(&connection)
            .cloned()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_price_is_only_known_for_the_us_and_says_where_from() {
        let price = Price::bigquery_list("us").unwrap();
        assert!(
            matches!(price.origin, PriceOrigin::ListPrice { ref url, .. } if url.starts_with("https://"))
        );
        assert_eq!(Price::bigquery_list("EU"), None);
        assert_eq!(Price::bigquery_list("us-west1"), None);
    }

    #[test]
    fn rules_survive_a_restart_and_a_broken_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let rules = SpendRules {
            price: Price::bigquery_list("US"),
            query_cap: Decimal::parse("0.5"),
            over_cap: OverCap::Block,
            ..Default::default()
        };
        SpendBook::update_in(dir.path(), a, rules.clone()).unwrap();
        SpendBook::update_in(dir.path(), b, SpendRules::default()).unwrap();
        let book = SpendBook::load_from(dir.path()).unwrap();
        assert_eq!(book.rules(a), rules);
        assert!(!book.rules(b).guards());
        std::fs::write(dir.path().join(FILE), "{").unwrap();
        assert!(SpendBook::load_from(dir.path()).is_err());
        assert!(SpendBook::update_in(dir.path(), a, rules).is_err());
    }

    #[test]
    fn two_writers_do_not_undo_each_other() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for i in 0..8u128 {
                let dir = dir.path();
                scope.spawn(move || {
                    SpendBook::change_in(dir, Uuid::from_u128(i), |r| r.pays_for_slots = true)
                        .unwrap();
                });
            }
        });
        let book = SpendBook::load_from(dir.path()).unwrap();
        assert!((0..8u128).all(|i| book.rules(Uuid::from_u128(i)).pays_for_slots));
    }

    #[test]
    fn a_blocking_cap_becomes_a_byte_limit() {
        let mut rules = SpendRules {
            price: Price::bigquery_list("US"),
            query_cap: Decimal::parse("6.25"),
            over_cap: OverCap::Block,
            ..Default::default()
        };
        assert_eq!(rules.blocking_bytes(), Some(1 << 40));
        rules.pays_for_slots = true;
        assert_eq!(rules.blocking_bytes(), None);
        rules.pays_for_slots = false;
        rules.over_cap = OverCap::Ask;
        assert_eq!(rules.blocking_bytes(), None);
    }

    #[test]
    fn currencies_are_codes() {
        assert_eq!(currency_code(" eur ").as_deref(), Some("EUR"));
        assert_eq!(currency_code("$"), None);
        assert_eq!(currency_code("euro"), None);
    }
}
