//! The ledger added up: by query, tab, user, warehouse or day, and against a
//! monthly budget.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::decimal::{Decimal, Money};
use super::ledger::{Ledger, NoAmount, Source};
use super::settings::Budget;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    Query,
    Tab,
    User,
    Warehouse,
    Day,
}

impl By {
    pub const ALL: [Self; 5] = [
        Self::Query,
        Self::Tab,
        Self::User,
        Self::Warehouse,
        Self::Day,
    ];
}

/// A sum that never hides what it could not add.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Total {
    /// Queries counted; 0 when the sum comes from warehouse totals.
    pub runs: u64,
    pub quantity: Decimal,
    /// Paid for while idle, where reported. Part of `quantity`.
    pub idle: Option<Decimal>,
    pub cost: Option<Money>,
    /// Entries left out of `cost` because they have no amount. Slots count
    /// apart: they never have one.
    pub unpriced: u64,
    pub on_slots: u64,
}

impl Total {
    fn add(&mut self, quantity: Option<Decimal>, cost: &Result<Money, NoAmount>) {
        if let Some(sum) = quantity.and_then(|q| self.quantity.plus(q)) {
            self.quantity = sum;
        }
        match (cost, &mut self.cost) {
            (Err(NoAmount::Slots), _) => self.on_slots += 1,
            (Err(_), _) => self.unpriced += 1,
            (Ok(money), None) => self.cost = Some(money.clone()),
            (Ok(money), Some(sum)) => match sum.amount.plus(money.amount) {
                Some(amount) if sum.currency == money.currency => sum.amount = amount,
                _ => self.unpriced += 1,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// `None` when the records name nothing: a run from outside SQLly's tabs,
    /// a query that used no warehouse.
    pub name: Option<String>,
    pub total: Total,
}

/// The bill: warehouse totals where the vendor bills warehouses, otherwise
/// the sum of the queries.
pub fn total(ledger: &Ledger) -> Total {
    sum(ledger, |_| true)
}

fn sum(ledger: &Ledger, wanted: impl Fn(NaiveDate) -> bool) -> Total {
    let mut total = Total::default();
    if ledger.warehouses.is_empty() {
        for query in &ledger.queries {
            if query
                .started
                .is_none_or(|started| wanted(started.date_naive()))
            {
                total.runs += 1;
                total.add(query.quantity, &query.cost);
            }
        }
    } else {
        for day in ledger.warehouses.iter().filter(|w| wanted(w.day)) {
            total.add(Some(day.quantity), &day.cost);
            total.idle = plus(total.idle, day.idle);
        }
    }
    total
}

fn plus(a: Option<Decimal>, b: Option<Decimal>) -> Option<Decimal> {
    match (a, b) {
        (Some(a), Some(b)) => a.plus(b),
        (a, b) => a.or(b),
    }
}

/// Rows from the most to the least expensive; days newest first.
pub fn group(ledger: &Ledger, by: By) -> Vec<Row> {
    let mut groups: BTreeMap<Option<String>, (Option<String>, Total)> = BTreeMap::new();
    let billed_by_warehouse =
        matches!(by, By::Warehouse | By::Day) && !ledger.warehouses.is_empty();
    if billed_by_warehouse {
        for day in &ledger.warehouses {
            let name = match by {
                By::Day => day.day.to_string(),
                _ => day.warehouse.clone(),
            };
            let (_, total) = groups
                .entry(Some(name.clone()))
                .or_insert_with(|| (Some(name), Total::default()));
            total.add(Some(day.quantity), &day.cost);
            total.idle = plus(total.idle, day.idle);
        }
    }
    for query in &ledger.queries {
        let name = match by {
            By::Query => Some(match &query.text {
                Some(text) => one_line(text),
                None => query.id.clone(),
            }),
            By::Tab => query.tab.clone(),
            By::User => query.user.clone(),
            By::Warehouse => query.warehouse.clone(),
            By::Day => query.started.map(|t| t.date_naive().to_string()),
        };
        let key = match by {
            By::Query => query.fingerprint.clone().or_else(|| Some(query.id.clone())),
            _ => name.clone(),
        };
        if billed_by_warehouse {
            // Only the run count: the cost is already in the warehouse's.
            if let Some((_, total)) = groups.get_mut(&key) {
                total.runs += 1;
            }
            continue;
        }
        let (_, total) = groups
            .entry(key)
            .or_insert_with(|| (name, Total::default()));
        total.runs += 1;
        total.add(query.quantity, &query.cost);
    }
    let mut rows: Vec<Row> = groups
        .into_values()
        .map(|(name, total)| Row { name, total })
        .collect();
    if by == By::Day {
        rows.sort_by(|a, b| b.name.cmp(&a.name));
    } else {
        let amount = |row: &Row| row.total.cost.as_ref().map(|m| m.amount);
        rows.sort_by(|a, b| {
            amount(b)
                .cmp(&amount(a))
                .then_with(|| b.total.quantity.cmp(&a.total.quantity))
        });
    }
    rows
}

const NAME_CHARS: usize = 200;

fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(NAME_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

/// This month against the budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetState {
    pub spent: Option<Money>,
    pub percent: Option<u64>,
    /// The highest alert level reached.
    pub reached: Option<u64>,
    /// The ledger does not hold the whole month, or some of it has no
    /// amount: the real figure is at least this.
    pub at_least: bool,
}

pub fn budget_state(ledger: &Ledger, budget: &Budget) -> BudgetState {
    let today = ledger.read_at.date_naive();
    let month = sum(ledger, |day| {
        (day.year(), day.month()) == (today.year(), today.month())
    });
    let percent = month
        .cost
        .as_ref()
        .and_then(|m| m.amount.percent_of(budget.month));
    BudgetState {
        percent,
        reached: percent.and_then(|p| budget.alert_at.iter().copied().filter(|a| p >= *a).max()),
        at_least: ledger.days < today.day()
            || month.unpriced > 0
            || !ledger.problems.is_empty()
            || ledger.warehouses_cut
            // Other people spend from the same budget.
            || ledger.sources.contains(&Source::BigQueryOwnJobs)
            || (ledger.warehouses.is_empty() && ledger.truncated()),
        spent: month.cost,
    }
}

const ALERTS_FILE: &str = "alerts.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Sent {
    month: String,
    percent: u64,
}

fn month_of(at: DateTime<Utc>) -> String {
    at.format("%Y-%m").to_string()
}

fn sent(dir: &Path) -> std::io::Result<BTreeMap<Uuid, Sent>> {
    match std::fs::read(dir.join(ALERTS_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

/// Whether this level was already reported this month.
pub fn already_sent(
    dir: &Path,
    connection: Uuid,
    percent: u64,
    at: DateTime<Utc>,
) -> std::io::Result<bool> {
    Ok(sent(dir)?
        .get(&connection)
        .is_some_and(|s| s.month == month_of(at) && s.percent >= percent))
}

pub fn mark_sent(
    dir: &Path,
    connection: Uuid,
    percent: u64,
    at: DateTime<Utc>,
) -> std::io::Result<()> {
    super::locked(dir, || {
        let mut all = sent(dir)?;
        all.insert(
            connection,
            Sent {
                month: month_of(at),
                percent,
            },
        );
        crate::lance_util::write_json_atomic(&dir.join(ALERTS_FILE), &all)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::Warehouse;
    use crate::spend::ledger::{LedgerQuery, WarehouseDay};

    fn usd(text: &str) -> Money {
        Money {
            amount: Decimal::parse(text).unwrap(),
            currency: "USD".into(),
        }
    }

    fn query(id: &str, day: &str, cost: Result<Money, NoAmount>) -> LedgerQuery {
        LedgerQuery {
            id: id.into(),
            user: Some("ana".into()),
            warehouse: Some("WH".into()),
            tag: None,
            started: Some(format!("{day}T10:00:00Z").parse().unwrap()),
            text: Some("SELECT\n 1".into()),
            fingerprint: Some("f".into()),
            quantity: Some(Decimal::ONE),
            cost,
            tab: None,
        }
    }

    fn ledger(queries: Vec<LedgerQuery>, warehouses: Vec<WarehouseDay>) -> Ledger {
        Ledger {
            warehouse: Warehouse::Snowflake,
            read_at: "2026-12-20T00:00:00Z".parse().unwrap(),
            days: 30,
            all_queries: queries.len() as u64,
            queries,
            warehouses,
            warehouses_cut: false,
            price: None,
            problems: Vec::new(),
            sources: Vec::new(),
        }
    }

    #[test]
    fn the_same_query_is_one_row_and_missing_amounts_are_counted() {
        let ledger = ledger(
            vec![
                query("a", "2026-12-01", Ok(usd("1.10"))),
                query("b", "2026-12-02", Ok(usd("2.20"))),
                query("c", "2026-12-02", Err(NoAmount::NotReported)),
                query("d", "2026-12-02", Err(NoAmount::Slots)),
            ],
            Vec::new(),
        );
        let rows = group(&ledger, By::Query);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name.as_deref(), Some("SELECT 1"));
        assert_eq!(rows[0].total.cost, Some(usd("3.30")));
        assert_eq!((rows[0].total.unpriced, rows[0].total.on_slots), (1, 1));
        assert_eq!(group(&ledger, By::Day).len(), 2);
        assert_eq!(group(&ledger, By::Tab)[0].name, None);
    }

    #[test]
    fn a_warehouse_bill_includes_idle_time_and_is_not_counted_twice() {
        let day = WarehouseDay {
            warehouse: "WH".into(),
            day: "2026-12-02".parse().unwrap(),
            quantity: Decimal::whole(5),
            idle: Some(Decimal::whole(4)),
            cost: Ok(usd("10")),
        };
        let ledger = ledger(vec![query("a", "2026-12-02", Ok(usd("2")))], vec![day]);
        assert_eq!(total(&ledger).cost, Some(usd("10")));
        let rows = group(&ledger, By::Warehouse);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].total.cost, Some(usd("10")));
        assert_eq!(
            (rows[0].total.runs, rows[0].total.idle),
            (1, Some(Decimal::whole(4)))
        );
    }

    #[test]
    fn two_currencies_are_never_added() {
        let eur = Money {
            currency: "EUR".into(),
            ..usd("1")
        };
        let ledger = ledger(
            vec![
                query("a", "2026-12-01", Ok(usd("1"))),
                query("b", "2026-12-01", Ok(eur)),
            ],
            Vec::new(),
        );
        let total = total(&ledger);
        assert_eq!((total.cost, total.unpriced), (Some(usd("1")), 1));
    }

    #[test]
    fn the_budget_counts_this_month_only_and_admits_gaps() {
        let budget = Budget {
            month: Decimal::whole(10),
            alert_at: vec![50, 80, 100],
        };
        let mut ledger = ledger(
            vec![
                query("a", "2026-11-30", Ok(usd("100"))),
                query("b", "2026-12-02", Ok(usd("8.5"))),
            ],
            Vec::new(),
        );
        let state = budget_state(&ledger, &budget);
        assert_eq!((state.percent, state.reached), (Some(85), Some(80)));
        assert!(!state.at_least);
        ledger.sources = vec![Source::BigQueryOwnJobs];
        assert!(budget_state(&ledger, &budget).at_least, "own jobs only");
        ledger.sources.clear();
        ledger.warehouses_cut = true;
        assert!(budget_state(&ledger, &budget).at_least, "cut short");
        ledger.warehouses_cut = false;
        ledger.days = 7;
        assert!(budget_state(&ledger, &budget).at_least);
    }

    #[test]
    fn an_alert_goes_out_once_per_level_and_month() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::from_u128(1);
        let december: DateTime<Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
        let january: DateTime<Utc> = "2027-01-02T00:00:00Z".parse().unwrap();
        assert!(!already_sent(dir.path(), id, 80, december).unwrap());
        mark_sent(dir.path(), id, 80, december).unwrap();
        assert!(already_sent(dir.path(), id, 80, december).unwrap());
        assert!(!already_sent(dir.path(), id, 100, december).unwrap());
        assert!(!already_sent(dir.path(), id, 80, january).unwrap());
    }
}
