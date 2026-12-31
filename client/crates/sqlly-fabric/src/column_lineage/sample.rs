//! What the sample tenant adds for column lineage: the SQL that its
//! warehouse and SQL endpoint hold, the columns their catalogs list, and
//! one OpenLineage event. Together with the sample definitions they show
//! every evidence level, every effect and several kinds of unknown.

use chrono::{DateTime, Utc};

use super::build::{CatalogModule, KnownTable};
use super::load::Material;
use crate::definition::decode_definition;
use crate::model::ResourceKey;
use crate::sample::{
    DEV_BRONZE, DEV_GOLD, DEV_GOLD_SQL, DEV_SILVER, DEV_WAREHOUSE, SampleTenant, WS_DEV,
    sample_tenant,
};

/// The question the sample opens with.
pub const TABLE: &str = "Larkspur Sales [Dev] \u{203a} GoldLakehouse \u{203a} dbo.orders";
pub const COLUMN: &str = "Region";

const MAX_PART_BYTES: usize = 8 * 1024 * 1024;

const WAREHOUSE_SQL: &[(&str, Option<&str>)] = &[
    (
        "vw_revenue_by_region",
        Some(
            "CREATE VIEW dbo.vw_revenue_by_region AS\nSELECT o.Region, SUM(o.Total) AS Revenue, COUNT(*) AS Orders\nFROM GoldLakehouse.dbo.orders AS o\nGROUP BY o.Region;",
        ),
    ),
    (
        "vw_orders_export",
        Some("CREATE VIEW dbo.vw_orders_export AS\nSELECT * FROM GoldLakehouse.dbo.orders;"),
    ),
    (
        "load_revenue_history",
        Some(
            "CREATE PROCEDURE dbo.load_revenue_history AS\nBEGIN\n    INSERT INTO dbo.revenue_history (Day, Region, Revenue)\n    SELECT CAST(OrderTs AS date), Region, SUM(Total)\n    FROM GoldLakehouse.dbo.orders\n    GROUP BY CAST(OrderTs AS date), Region;\nEND;",
        ),
    ),
    (
        "vw_region_trend",
        Some(
            "CREATE VIEW dbo.vw_region_trend AS\nSELECT Day, Region, Revenue,\n       LAG(Revenue) OVER (PARTITION BY Region ORDER BY Day) AS PreviousRevenue\nFROM dbo.revenue_history;",
        ),
    ),
    (
        "archive_orders",
        Some(
            "CREATE PROCEDURE dbo.archive_orders @target sysname AS\nBEGIN\n    DECLARE @sql nvarchar(max) = N'INSERT INTO dbo.' + QUOTENAME(@target)\n        + N' SELECT OrderId, Region FROM GoldLakehouse.dbo.orders';\n    EXEC sp_executesql @sql;\nEND;",
        ),
    ),
    // Target could belong to either partner table: neither's columns are in
    // anything that was read.
    (
        "vw_region_targets",
        Some(
            "CREATE VIEW dbo.vw_region_targets AS\nSELECT o.Region, Target, SUM(o.Total) AS Actual\nFROM GoldLakehouse.dbo.orders AS o\nJOIN PartnerData.dbo.region_targets AS t ON t.RegionCode = o.Region\nJOIN PartnerData.dbo.region_managers AS m ON m.RegionCode = o.Region\nGROUP BY o.Region, Target;",
        ),
    ),
    // Names the column in a comment and nowhere else.
    (
        "vw_order_days",
        Some(
            "CREATE VIEW dbo.vw_order_days AS\n-- Region is left out: use vw_revenue_by_region for that.\nSELECT CAST(OrderTs AS date) AS Day, COUNT(*) AS Orders\nFROM GoldLakehouse.dbo.orders\nGROUP BY CAST(OrderTs AS date);",
        ),
    ),
    ("vw_partner_orders", None),
];

const ENDPOINT_SQL: &[(&str, Option<&str>)] = &[(
    "vw_large_orders",
    Some(
        "CREATE VIEW dbo.vw_large_orders AS\nSELECT OrderId, CustomerId, Total\nFROM dbo.orders\nWHERE Total > 1000 AND Region IS NOT NULL;",
    ),
)];

fn key(item: &str) -> ResourceKey {
    ResourceKey {
        workspace_id: WS_DEV.into(),
        item_id: item.into(),
    }
}

fn table(item: &str, name: &str, columns: &str) -> KnownTable {
    KnownTable {
        item: key(item),
        schema: "dbo".into(),
        name: name.into(),
        columns: columns.split_whitespace().map(str::to_string).collect(),
    }
}

/// The columns the sample's catalogs list.
pub fn sample_known_tables() -> Vec<KnownTable> {
    vec![
        table(
            DEV_BRONZE,
            "raw_orders",
            "OrderId CustomerId Total Region Tags OrderTs",
        ),
        table(DEV_BRONZE, "raw_customers", "CustomerId email LoyaltyTier"),
        table(
            DEV_SILVER,
            "orders",
            "OrderId CustomerId Total Region Tags OrderTs",
        ),
        table(DEV_SILVER, "customers", "CustomerId Email LoyaltyTier"),
        table(
            DEV_GOLD,
            "orders",
            "OrderId CustomerId Total Region Tags OrderTs",
        ),
        table(DEV_GOLD, "daily_revenue", "Day Region Revenue"),
        table(DEV_WAREHOUSE, "revenue_history", "Day Region Revenue"),
    ]
}

/// The SQL the sample's warehouse and SQL endpoint hold.
pub fn sample_modules() -> Vec<CatalogModule> {
    [(DEV_WAREHOUSE, WAREHOUSE_SQL), (DEV_GOLD_SQL, ENDPOINT_SQL)]
        .into_iter()
        .flat_map(|(item, list)| {
            list.iter().map(move |(name, sql)| CatalogModule {
                item: key(item),
                schema: "dbo".into(),
                name: (*name).into(),
                sql: sql.map(str::to_string),
            })
        })
        .collect()
}

/// A run of an outside Spark job, as its OpenLineage listener reported it.
pub fn sample_openlineage_event(now: DateTime<Utc>) -> String {
    let dataset = |name: &str| {
        serde_json::json!({
            "namespace": format!("fabric-lakehouse://{WS_DEV}"),
            "name": name,
        })
    };
    let input = |name: &str, field: &str, kind: &str, subtype: &str| {
        let mut d = dataset(name);
        d["field"] = field.into();
        d["transformations"] = serde_json::json!([{ "type": kind, "subtype": subtype }]);
        d
    };
    let mut output = dataset("GoldLakehouse.dbo.daily_revenue");
    output["facets"] = serde_json::json!({
        "columnLineage": {
            "_producer": "https://github.com/OpenLineage/OpenLineage/tree/main/integration/spark",
            "_schemaURL": "https://openlineage.io/spec/facets/1-2-0/ColumnLineageDatasetFacet.json",
            "fields": {
                "Day": { "inputFields": [input("GoldLakehouse.dbo.orders", "OrderTs", "DIRECT", "TRANSFORMATION")] },
                "Region": { "inputFields": [input("GoldLakehouse.dbo.orders", "Region", "DIRECT", "IDENTITY")] },
                "Revenue": { "inputFields": [input("GoldLakehouse.dbo.orders", "Total", "DIRECT", "AGGREGATION")] },
            },
            "dataset": [input("GoldLakehouse.dbo.orders", "Region", "INDIRECT", "GROUP_BY")],
        }
    });
    serde_json::json!({
        "eventType": "COMPLETE",
        "eventTime": (now - chrono::Duration::hours(2)).to_rfc3339(),
        "producer": "https://github.com/OpenLineage/OpenLineage/tree/main/integration/spark",
        "schemaURL": "https://openlineage.io/spec/2-0-2/OpenLineage.json#/$defs/RunEvent",
        "run": { "runId": "0193f2a4-7c1e-7d3b-9a52-6e8f1b2c3d4e" },
        "job": { "namespace": "larkspur-spark", "name": "daily_revenue_rollup" },
        "inputs": [dataset("GoldLakehouse.dbo.orders")],
        "outputs": [output],
    })
    .to_string()
}

/// Everything the sample tenant can say about columns.
pub fn sample_material(now: DateTime<Utc>) -> Material {
    material_of(&sample_tenant(now), now)
}

/// [`sample_material`] for a tenant that is already built.
pub fn material_of(tenant: &SampleTenant, now: DateTime<Utc>) -> Material {
    Material {
        items: tenant.inventory.items.clone(),
        workspaces: tenant
            .inventory
            .workspaces
            .iter()
            .map(|w| (w.id.clone(), w.display_name.clone()))
            .collect(),
        definitions: tenant
            .definitions
            .iter()
            .map(|(k, raw)| (k.clone(), decode_definition(raw, MAX_PART_BYTES)))
            .collect(),
        tables: sample_known_tables(),
        modules: sample_modules(),
        aliases: Vec::new(),
        loose: Vec::new(),
        events: vec![("openlineage.json".into(), sample_openlineage_event(now))],
        refused: tenant
            .denied_definitions
            .iter()
            .map(|k| {
                (
                    k.clone(),
                    "HTTP 403: the signed-in identity may not read this definition.".into(),
                )
            })
            .collect(),
        sql_read: Vec::new(),
        unlisted: tenant
            .inventory
            .failed_workspaces
            .iter()
            .map(|w| (w.name.clone(), w.reason.clone()))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column_lineage::graph::{ColumnGraph, Limits};
    use crate::column_lineage::impact::{Effect, impact, sources, target};
    use crate::column_lineage::testkit::{labels, links, unknowns};

    fn graph() -> ColumnGraph {
        sample_material(Utc::now())
            .build(Limits::default(), &|| false, &mut |_, _| {})
            .expect("not cancelled")
    }

    #[test]
    fn the_sample_shows_every_evidence_level_and_effect() {
        let g = graph();
        let i = impact(
            &g,
            &target(&g, TABLE, COLUMN).expect("the opening question"),
        );
        for level in ["observed", "declared", "parsed", "name_match"] {
            assert!(
                links(&g).iter().any(|l| l.ends_with(level)),
                "no {level} link"
            );
        }
        let dev = "Larkspur Sales [Dev]";
        assert_eq!(
            labels(&i, Effect::Breaks),
            [
                format!("{dev}.GoldLakehouse.dbo.vw_large_orders"),
                "SalesWarehouse.dbo.vw_region_targets".into(),
                "SalesWarehouse.dbo.vw_revenue_by_region".into(),
                "SalesWarehouse.dbo.load_revenue_history".into(),
                format!("{dev}.Sales"),
                "daily_revenue_rollup".into(),
                format!("{dev}.Sales.Sales[Total Revenue]"),
                format!("{dev}.Daily Revenue.Revenue by day.clusteredBarChart revenue_by_region"),
            ]
        );
        assert_eq!(
            labels(&i, Effect::Changes),
            [
                "SalesWarehouse.dbo.vw_orders_export".to_string(),
                // Writes whole rows into the table, by name.
                format!("{dev}.GoldLoad.Copy orders to Gold"),
            ]
        );
        assert_eq!(
            labels(&i, Effect::Stale),
            ["SalesWarehouse.dbo.vw_region_trend"]
        );
        // Dynamic SQL that names the column, and a load into a table of the
        // same name in a lakehouse the definition does not say. A comment
        // comes last.
        let open: Vec<(&str, &str)> = i
            .open
            .iter()
            .map(|o| (o.reason.id(), o.label.as_str()))
            .collect();
        assert_eq!(
            open,
            [
                ("dynamic", "SalesWarehouse \u{203a} dbo.archive_orders"),
                ("outside_source", "SilverIngest \u{203a} Land raw orders"),
                (
                    "only_in_comments",
                    "SalesWarehouse \u{203a} dbo.vw_order_days"
                ),
            ]
        );
        let reasons: std::collections::BTreeSet<&str> =
            g.unknowns.iter().map(|u| u.reason.id()).collect();
        for want in ["ambiguous", "dynamic", "not_readable", "outside_source"] {
            assert!(reasons.contains(want), "{want} in {:?}", unknowns(&g));
        }
        // Silver is only joined to Gold by a copy with no written mapping.
        let s = sources(&g, &target(&g, TABLE, COLUMN).expect("column"));
        assert_eq!((s.columns.len(), s.possible.len()), (0, 1));
    }

    #[test]
    fn a_name_that_fits_three_stages_asks_which_one() {
        let g = graph();
        assert!(target(&g, "GoldLakehouse.dbo.orders", COLUMN).is_err());
        let plain = target(
            &g,
            "[Larkspur Sales [Dev]]].GoldLakehouse.dbo.orders",
            COLUMN,
        );
        assert_eq!(plain, target(&g, TABLE, COLUMN));
        assert!(plain.is_ok());
    }
}
