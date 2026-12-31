//! What an Azure Data Explorer cluster costs, why, and what one change would
//! save.
//!
//! Every figure is an estimate built from inputs the caller shows and unit
//! prices from the public Azure Retail Prices list. Money and quantities are
//! exact decimals ([`Decimal`]); a price that is not known makes the figure
//! that needs it `None`, never zero, and a [`Total`] names what it lacks.

mod cache;
mod decimal;
mod estimate;
mod exports;
mod fabric;
mod logs;
mod prices;
mod savings;
mod sku;
mod usage;

pub use cache::{
    AgeProfile, HotSpan, Kept, age_profile_command, cache_utilization, hot_span, hot_window_script,
    nodes_for_cache, retention,
};
pub use decimal::{Decimal, bytes_to_gb};
pub use estimate::{
    Estimate, Inputs, Line, LineKind, LineUnit, SkuOption, Total, estimate, node_month, sku_options,
};
pub use exports::{CostExportQuery, cost_export_query};
pub use fabric::{FABRIC_SKUS, FabricCost, FabricInputs, fabric_costs};
pub use logs::{TierChoice, commitment_choices, ingestion_query};
pub use prices::{
    Billing, ManualKey, PriceBook, PriceError, PricePage, PriceScope, PriceSource, Quote, Tiered,
    parse_page, price_urls,
};
pub use savings::{
    AzTarget, arm_fragment, autoscale_saving, autoscale_script, autostop_script, resize_script,
    start_stop_script, stopped_saving,
};
pub use sku::{Family, SKUS, Sku, sku};
pub use usage::{
    ClusterNodes, CpuBy, CpuShare, DatabaseSize, FREE_LIMITS, FreeLimits, INGEST_DAYS, Ingestion,
    LARGE_EXTENT_COUNT, TableSize, cluster_nodes, cpu_shares, cpu_shares_command, database_sizes,
    ingestion, ingestion_command, region_of_host, schema_counts, schema_counts_command, split,
    table_sizes,
};

/// Hours in a billing month, as the Azure calculator counts them.
pub const HOURS_PER_MONTH: u64 = 730;
