//! KQL over an Azure cost export loaded into Kusto. The columns are those of
//! the FOCUS cost and usage file, which Cost Management exports and FinOps
//! hubs load (learn.microsoft.com/azure/cost-management-billing/
//! dataset-schema/cost-usage-details-focus).

use crate::text::{entity, string_literal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CostExportQuery {
    /// Month by month, by service.
    ByService,
    /// Every Azure Data Explorer cluster, by meter.
    DataExplorer,
    /// Log Analytics workspaces, by meter.
    LogAnalytics,
    /// Resources whose cost rose most since the month before.
    Increases,
    /// Reservations and savings plans paid for and not used.
    UnusedCommitments,
    /// Cost by the value of one tag.
    ByTag,
    /// Days that stand out from the usual pattern.
    UnusualDays,
}

impl CostExportQuery {
    pub const ALL: [Self; 7] = [
        Self::ByService,
        Self::DataExplorer,
        Self::LogAnalytics,
        Self::Increases,
        Self::UnusedCommitments,
        Self::ByTag,
        Self::UnusualDays,
    ];
}

/// The query over `table`. Sums are decimal, and never mix currencies.
pub fn cost_export_query(query: CostExportQuery, table: &str, tag: &str) -> String {
    // Exports loaded from CSV may hold dates, costs and tags as text.
    let source = format!(
        "{}\n| extend Day = startofday(todatetime(ChargePeriodStart)), Cost = todecimal(EffectiveCost)",
        entity(table)
    );
    let clusters = "ResourceId has 'microsoft.kusto/clusters'";
    let workspaces = "ResourceId has 'microsoft.operationalinsights/workspaces'";
    let by_meter = |filter: &str| {
        format!(
            "{source}\n| where Day >= startofday(ago(30d)) and {filter}\n| summarize Cost = sum(Cost) by ResourceName, x_SkuMeterCategory, x_SkuMeterName, BillingCurrency\n| sort by Cost desc"
        )
    };
    match query {
        CostExportQuery::ByService => format!(
            "{source}\n| where Day >= startofmonth(ago(365d))\n| summarize Cost = sum(Cost) by Month = startofmonth(Day), ServiceName, BillingCurrency\n| sort by Month desc, Cost desc"
        ),
        CostExportQuery::DataExplorer => by_meter(clusters),
        CostExportQuery::LogAnalytics => by_meter(workspaces),
        CostExportQuery::Increases => format!(
            "let ThisMonth = startofmonth(now());\nlet LastMonth = startofmonth(ThisMonth - 1d);\nlet MonthBefore = startofmonth(LastMonth - 1d);\n{source}\n| where Day >= MonthBefore and Day < ThisMonth\n| summarize Before = sumif(Cost, Day < LastMonth), After = sumif(Cost, Day >= LastMonth) by ResourceId, BillingCurrency\n| extend Increase = After - Before\n| where Increase > decimal(0)\n| top 50 by Increase desc"
        ),
        CostExportQuery::UnusedCommitments => format!(
            "{source}\n| where Day >= startofday(ago(30d)) and CommitmentDiscountStatus == 'Unused'\n| summarize Unused = sum(Cost) by CommitmentDiscountName, CommitmentDiscountType, BillingCurrency\n| sort by Unused desc"
        ),
        CostExportQuery::ByTag => format!(
            "{source}\n| where Day >= startofday(ago(30d))\n| extend Tag = tostring(todynamic(tostring(Tags))[{}])\n| summarize Cost = sum(Cost) by Tag, BillingCurrency\n| sort by Cost desc",
            string_literal(tag)
        ),
        CostExportQuery::UnusualDays => format!(
            "{source}\n| where Day >= startofday(ago(90d)) and Day < startofday(now())\n| make-series Cost = sum(todouble(Cost)) default = 0.0 on Day from startofday(ago(90d)) to startofday(now()) step 1d by ServiceName, BillingCurrency\n| extend (Unusual, Score, Expected) = series_decompose_anomalies(Cost)\n| mv-expand Day to typeof(datetime), Cost to typeof(real), Unusual to typeof(real), Expected to typeof(real)\n| where Unusual != 0\n| project Day, ServiceName, Cost, Expected, BillingCurrency\n| sort by Day desc"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_query_quotes_its_table_and_keeps_currencies_apart() {
        for query in CostExportQuery::ALL {
            let text = cost_export_query(query, "it's\n| take 1", "a']) | x");
            assert!(text.contains(r"['it\'s\n| take 1']"), "{text}");
            assert!(text.contains("BillingCurrency"), "{text}");
            assert!(!text.contains("a'])"), "{text}");
        }
        let tag = cost_export_query(CostExportQuery::ByTag, "Costs", "cost center");
        assert!(tag.contains("['cost center']"));
    }
}
