//! Splitting a capacity's price by who used it.
//!
//! A provisioned capacity costs the same however much it is used, so each
//! amount here is a share of a price that is paid anyway. Usage billed on
//! demand is an extra charge and is kept apart; usage Fabric does not bill
//! is counted and not priced.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::table::{Table, cell, number_in, time};
use crate::export::{csv_field, md_cell};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Billing {
    /// Ran on the provisioned capacity.
    Capacity,
    /// Billed separately, at the on-demand rate.
    OnDemand,
    /// The source does not say. Older events carry no billing mode.
    Unknown,
    /// Preview work Fabric does not bill.
    Unbilled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub capacity_id: String,
    pub capacity_name: String,
    pub workspace: String,
    pub domain: String,
    pub item: String,
    pub item_kind: String,
    pub date: Option<NaiveDate>,
    pub cu_seconds: f64,
    pub billing: Billing,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedUsage {
    pub usage: Vec<Usage>,
    /// Rows without a readable amount, and total rows.
    pub skipped: usize,
}

/// Reads usage from [`super::kql::usage`], from an export of the Fabric
/// Chargeback app, or from any table with a workspace and CU seconds.
pub fn parse_usage(table: &Table) -> Result<ParsedUsage, String> {
    let milliseconds = table.column(&["capacityUnitMs"]);
    let seconds = table.column(&["CU (s)", "cuSeconds", "Utilization (CU)", "Total CU (s)"]);
    let (amount, per_second) = match (milliseconds, seconds) {
        (Some(c), _) => (c, 1000.0),
        (None, Some(c)) => (c, 1.0),
        (None, None) => return Err("CU (s)".into()),
    };
    let workspace = table
        .column(&["workspaceName", "workspace"])
        .ok_or_else(|| "Workspace name".to_string())?;
    let capacity_id = table.column(&["capacityId"]);
    let capacity = table.column(&["capacityName", "capacity"]);
    let domain = table.column(&["workspaceDomain", "domainName", "domain"]);
    let item = table.column(&["itemName", "item"]);
    let kind = table.column(&["itemKind", "itemType"]);
    let date = table.column(&["usageDate", "date", "day"]);
    let mode = table.column(&["billingMode"]);
    let release = table.column(&["releaseType"]);
    let decimals = table.decimals(Some(amount));
    let mut out = ParsedUsage::default();
    for row in &table.rows {
        let text = |c| cell(row, c).unwrap_or_default().to_string();
        let name = text(Some(workspace));
        let cu = cell(row, Some(amount)).and_then(|v| number_in(v, decimals));
        // A total row of a report would count everything twice.
        let is_total = [Some(workspace), capacity, domain]
            .into_iter()
            .any(|c| cell(row, c).is_some_and(|v| v.eq_ignore_ascii_case("total")));
        let (Some(cu), false) = (cu.filter(|c| *c >= 0.0), is_total) else {
            out.skipped += 1;
            continue;
        };
        let billing = if cell(row, release).is_some_and(|r| r.eq_ignore_ascii_case("preview")) {
            Billing::Unbilled
        } else {
            match cell(row, mode) {
                Some(m) if m.eq_ignore_ascii_case("Capacity") => Billing::Capacity,
                Some(m) if m.eq_ignore_ascii_case("OnDemand") => Billing::OnDemand,
                _ => Billing::Unknown,
            }
        };
        out.usage.push(Usage {
            capacity_id: text(capacity_id),
            capacity_name: text(capacity),
            workspace: name,
            domain: text(domain),
            item: text(item),
            item_kind: text(kind),
            date: cell(row, date).and_then(time).map(|t| t.date_naive()),
            cu_seconds: cu / per_second,
            billing,
        });
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum GroupBy {
    Workspace,
    Domain,
    Item,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Share {
    /// Empty when the source names no workspace or domain.
    pub name: String,
    /// The item's workspace and kind when grouped by item.
    pub detail: String,
    pub cu_hours: f64,
    /// Of all usage on the capacity, in percent.
    pub share_pct: f64,
    /// That share of the price. Not an extra charge.
    pub amount: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Chargeback {
    /// Largest first. The amounts add up to `paid`.
    pub shares: Vec<Share>,
    /// CU hours the shares divide the price by.
    pub cu_hours: f64,
    pub paid: Option<f64>,
    /// CU hours of `shares` whose source names no billing mode; some may
    /// have been billed on demand.
    pub unknown_mode_cu_hours: f64,
    /// Billed on demand, on top of `paid`.
    pub on_demand_cu_hours: f64,
    /// Preview usage, not billed.
    pub unbilled_cu_hours: f64,
    /// Days from the first to the last one with usage. A quiet day between
    /// them counts: the capacity was there to be used.
    pub days: usize,
}

impl Chargeback {
    /// Use as a percentage of what `units` provide over the days covered.
    /// `None` when the source has no dates.
    pub fn used_pct(&self, units: u32) -> Option<f64> {
        let available = f64::from(units) * 24.0 * self.days as f64;
        (available > 0.0).then(|| self.cu_hours / available * 100.0)
    }
}

/// Divides `paid`, the price of the capacity for the period, by use.
pub fn chargeback(usage: &[Usage], by: GroupBy, paid: Option<f64>) -> Chargeback {
    let mut groups: BTreeMap<(String, String), f64> = BTreeMap::new();
    let (mut total, mut unknown, mut on_demand, mut unbilled) = (0.0, 0.0, 0.0, 0.0);
    let mut days = BTreeSet::new();
    for u in usage {
        let hours = u.cu_seconds / 3600.0;
        days.extend(u.date);
        match u.billing {
            Billing::OnDemand => {
                on_demand += hours;
                continue;
            }
            Billing::Unbilled => {
                unbilled += hours;
                continue;
            }
            Billing::Unknown => unknown += hours,
            Billing::Capacity => {}
        }
        total += hours;
        let key = match by {
            GroupBy::Workspace => (u.workspace.clone(), String::new()),
            GroupBy::Domain => (u.domain.clone(), String::new()),
            GroupBy::Item => {
                let detail = [u.workspace.as_str(), u.item_kind.as_str()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" / ");
                (u.item.clone(), detail)
            }
        };
        *groups.entry(key).or_default() += hours;
    }
    let mut shares: Vec<Share> = groups
        .into_iter()
        .map(|((name, detail), cu_hours)| {
            let part = if total > 0.0 { cu_hours / total } else { 0.0 };
            Share {
                name,
                detail,
                cu_hours,
                share_pct: part * 100.0,
                amount: paid.filter(|_| total > 0.0).map(|p| p * part),
            }
        })
        .collect();
    shares.sort_by(|a, b| b.cu_hours.total_cmp(&a.cu_hours));
    Chargeback {
        shares,
        cu_hours: total,
        paid,
        unknown_mode_cu_hours: unknown,
        on_demand_cu_hours: on_demand,
        unbilled_cu_hours: unbilled,
        days: match (days.first(), days.last()) {
            (Some(first), Some(last)) => (*last - *first).num_days() as usize + 1,
            _ => 0,
        },
    }
}

/// CU seconds of each day, to notice later that a closed day changed.
pub fn daily_totals(usage: &[Usage]) -> BTreeMap<NaiveDate, f64> {
    let mut out = BTreeMap::new();
    for u in usage {
        if let Some(d) = u.date {
            *out.entry(d).or_default() += u.cu_seconds;
        }
    }
    out
}

/// A closed day whose usage changed between two reads.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Restated {
    pub date: NaiveDate,
    pub before_cu_hours: f64,
    pub after_cu_hours: f64,
}

/// Days both reads hold in full that differ by more than 1%. The first and
/// last day of each read are left out: a rolling range cuts them short. So
/// is anything within two days of `now`, when events may still arrive.
pub fn restated_days(
    before: &BTreeMap<NaiveDate, f64>,
    after: &BTreeMap<NaiveDate, f64>,
    now: DateTime<Utc>,
) -> Vec<Restated> {
    let inner = |days: &BTreeMap<NaiveDate, f64>| -> Option<(NaiveDate, NaiveDate)> {
        Some((*days.keys().next()?, *days.keys().next_back()?))
    };
    let (Some((b0, b1)), Some((a0, a1))) = (inner(before), inner(after)) else {
        return Vec::new();
    };
    before
        .iter()
        .filter(|(d, _)| **d > b0.max(a0) && **d < b1.min(a1))
        .filter(|(d, _)| (now.date_naive() - **d).num_days() > 2)
        .filter_map(|(d, old)| {
            let new = after.get(d).copied().unwrap_or_default();
            ((new - old).abs() > old.abs().max(new.abs()) * 0.01).then_some(Restated {
                date: *d,
                before_cu_hours: old / 3600.0,
                after_cu_hours: new / 3600.0,
            })
        })
        .collect()
}

/// The shares as CSV, with amounts in `currency`.
pub fn to_csv(report: &Chargeback, currency: &str) -> String {
    let mut out = format!(
        "name,detail,cu_hours,share_pct,share_of_paid_price_{}\n",
        currency.to_ascii_lowercase()
    );
    for s in &report.shares {
        out.push_str(&format!(
            "{},{},{:.4},{:.4},{}\n",
            csv_field(&s.name),
            csv_field(&s.detail),
            s.cu_hours,
            s.share_pct,
            s.amount.map(|a| format!("{a:.2}")).unwrap_or_default()
        ));
    }
    out
}

/// The shares as a Markdown table.
pub fn to_markdown(report: &Chargeback, currency: &str) -> String {
    let mut out = format!(
        "| Name | Detail | CU hours | Share | Share of paid price ({}) |\n|---|---|---:|---:|---:|\n",
        md_cell(currency)
    );
    for s in &report.shares {
        out.push_str(&format!(
            "| {} | {} | {:.2} | {:.1}% | {} |\n",
            md_cell(&s.name),
            md_cell(&s.detail),
            s.cu_hours,
            s.share_pct,
            s.amount
                .map_or_else(|| "n/a".to_string(), |a| format!("{a:.2}"))
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> ParsedUsage {
        parse_usage(&Table::parse(text)).unwrap()
    }

    const EVENTS: &str = "usageDate,workspaceName,workspaceDomain,itemName,itemKind,billingMode,releaseType,capacityUnitMs\n\
        2026-12-01T00:00:00Z,Sales,Retail,Load,Notebook,Capacity,Public,7200000\n\
        2026-12-01T00:00:00Z,Sales,Retail,Model,SemanticModel,Capacity,Public,3600000\n\
        2026-12-02T00:00:00Z,Finance,,Load,Notebook,,Public,3600000\n\
        2026-12-02T00:00:00Z,Finance,,Spark,Notebook,OnDemand,Public,36000000\n\
        2026-12-02T00:00:00Z,Finance,,New,Notebook,Capacity,Preview,18000000\n";

    #[test]
    fn shares_add_up_to_the_price_paid() {
        let r = chargeback(&parse(EVENTS).usage, GroupBy::Workspace, Some(1000.0));
        assert_eq!(r.cu_hours, 4.0);
        assert_eq!(r.shares[0].name, "Sales");
        assert_eq!(r.shares[0].amount, Some(750.0));
        let sum: f64 = r.shares.iter().filter_map(|s| s.amount).sum();
        assert!((sum - 1000.0).abs() < 1e-9);
        assert_eq!(r.on_demand_cu_hours, 10.0);
        assert_eq!(r.unbilled_cu_hours, 5.0);
        assert_eq!(r.unknown_mode_cu_hours, 1.0);
        assert_eq!(r.used_pct(2), Some(4.0 / 96.0 * 100.0));
    }

    #[test]
    fn items_with_one_name_in_two_workspaces_stay_apart() {
        let r = chargeback(&parse(EVENTS).usage, GroupBy::Item, None);
        assert_eq!(r.shares.iter().filter(|s| s.name == "Load").count(), 2);
        assert!(r.shares.iter().all(|s| s.amount.is_none()));
    }

    #[test]
    fn a_report_export_in_seconds_reads_without_its_total() {
        let p = parse("Capacity name\tWorkspace name\tCU (s)\nF64\tSales\t3,600\nTotal\t\t3,600\n");
        assert_eq!((p.usage.len(), p.skipped), (1, 1));
        assert_eq!(p.usage[0].cu_seconds, 3600.0);
        assert_eq!(p.usage[0].billing, Billing::Unknown);
        let missing = Table::parse("Workspace name\nSales");
        assert_eq!(parse_usage(&missing), Err("CU (s)".into()));
    }

    #[test]
    fn a_decimal_comma_does_not_make_one_workspace_a_thousand_times_larger() {
        let p = parse("workspace;CU (s)\nSales;1,234\nFinance;12,5\n");
        let r = chargeback(&p.usage, GroupBy::Workspace, None);
        assert_eq!((p.skipped, r.shares[0].name.as_str()), (0, "Finance"));
    }

    #[test]
    fn a_quiet_day_counts_as_capacity_that_was_there() {
        let p = parse("usageDate,workspace,cuSeconds\n2026-12-01,a,86400\n2026-12-04,a,86400");
        let r = chargeback(&p.usage, GroupBy::Workspace, None);
        assert_eq!((r.days, r.used_pct(2)), (4, Some(25.0)));
    }

    #[test]
    fn no_usage_divides_nothing() {
        let r = chargeback(&[], GroupBy::Domain, Some(10.0));
        assert!(r.shares.is_empty());
        assert_eq!(r.used_pct(64), None);
    }

    #[test]
    fn only_whole_closed_days_count_as_restated() {
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let before: BTreeMap<_, _> = (1..=9).map(|d| (day(d), 3600.0)).collect();
        let mut after: BTreeMap<_, _> = (2..=10).map(|d| (day(d), 3600.0)).collect();
        for d in [2, 5, 8, 9] {
            after.insert(day(d), 7200.0);
        }
        let now = time("2026-12-10T00:00:00Z").unwrap();
        let found = restated_days(&before, &after, now);
        assert_eq!(found.iter().map(|r| r.date).collect::<Vec<_>>(), [day(5)]);
        assert_eq!(found[0].after_cu_hours, 2.0);
        assert!(restated_days(&before, &BTreeMap::new(), now).is_empty());
    }

    #[test]
    fn exports_guard_formulas() {
        let usage = parse("workspace,cuSeconds\n=cmd(),3600").usage;
        let r = chargeback(&usage, GroupBy::Workspace, Some(5.0));
        assert!(to_csv(&r, "EUR").contains("'=cmd()"));
        assert!(to_csv(&r, "EUR").contains("share_of_paid_price_eur"));
        assert!(to_markdown(&r, "EUR").contains("| 100.0% | 5.00 |"));
    }
}
