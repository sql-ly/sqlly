//! Log Analytics commitment tiers against pay as you go
//! (learn.microsoft.com/azure/azure-monitor/logs/cost-logs). They cover
//! Analytics tables only.

use super::{Decimal, PriceBook};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TierChoice {
    /// Committed gigabytes a day; `None` is pay as you go.
    pub gb_per_day: Option<u64>,
    pub month: Option<Decimal>,
    /// Ingest at least this much a day and the tier is the cheaper one.
    pub worth_it_from: Option<Decimal>,
}

/// Every choice for `gb_per_day`, pay as you go first. Use past a tier is
/// billed at the tier's own rate, so a day costs at least one whole tier.
pub fn commitment_choices(gb_per_day: Decimal, book: &PriceBook) -> Vec<TierChoice> {
    // A twelfth of 365 days, multiplied before dividing to stay exact.
    let month = |day: Decimal| day.times(Decimal::whole(365))?.over(Decimal::whole(12));
    let ingestion = book.logs_ingestion();
    let rate = ingestion
        .as_ref()
        .and_then(|t| month(gb_per_day).map(|gb| t.price_at(gb)))
        .filter(|rate| !rate.is_zero());
    let mut choices = vec![TierChoice {
        gb_per_day: None,
        month: month(gb_per_day).and_then(|gb| ingestion.as_ref()?.amount(gb)),
        worth_it_from: None,
    }];
    choices.extend(book.commitment_tiers().into_iter().map(|(size, price)| {
        let units = gb_per_day
            .over(Decimal::whole(size))
            .map(|u| u.max(Decimal::ONE));
        TierChoice {
            gb_per_day: Some(size),
            month: units.and_then(|u| month(price.times(u)?)),
            worth_it_from: rate.and_then(|rate| price.over(rate)),
        }
    }));
    choices
}

/// Billable gigabytes a day over the last month, to run in a workspace.
pub fn ingestion_query() -> &'static str {
    "// Billable gigabytes a day. Run it on the Log Analytics workspace.\nUsage\n| where TimeGenerated > startofday(ago(31d)) and TimeGenerated < startofday(now())\n| where IsBillable == true\n| summarize GB = sum(Quantity) / 1000 by Day = bin(TimeGenerated, 1d)\n| summarize AverageGBPerDay = avg(GB), SmallestDay = min(GB), LargestDay = max(GB)"
}

#[cfg(test)]
mod tests {
    use super::super::PriceScope;
    use super::super::prices::tests::{book, d};
    use super::*;

    #[test]
    fn compares_by_the_month_and_finds_the_break_even() {
        let at = |gb| commitment_choices(d(gb), &book());
        let choices = at("120");
        // 3,650 GB, the first five free, at 2.30.
        assert_eq!(choices[0].month, Some(d("8383.5")));
        // 1.2 units of 196 a day.
        assert_eq!(choices[1].gb_per_day, Some(100));
        assert_eq!(choices[1].month, Some(d("7154")));
        // 200 GB must be paid in full.
        let whole = choices[2].month.unwrap();
        assert!(whole > d("11193.33") && whole < d("11193.34"));
        let from = choices[1].worth_it_from.unwrap();
        assert!(from > d("85.2") && from < d("85.3"));
        assert_eq!(at("0")[0].month, Some(Decimal::ZERO));
    }

    #[test]
    fn without_prices_the_month_is_unknown() {
        let empty = PriceBook::new(
            PriceScope::new("eastus", "USD").unwrap(),
            Vec::new(),
            true,
            chrono::DateTime::UNIX_EPOCH,
        );
        let choices = commitment_choices(d("120"), &empty);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].month, None);
    }
}
