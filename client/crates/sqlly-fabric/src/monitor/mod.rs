//! Live requests, query history, query cost and workspace monitoring.
//!
//! Pure logic: the SQL and KQL to run, readers for what comes back, and the
//! sums made from it. Callers run the queries.

pub mod archive;
pub mod capacity_history;
pub mod correlate;
pub mod cost;
pub mod history;
pub mod kql;
pub mod live;
pub mod metrics_app;
pub mod plan_store;
pub mod pools;
pub mod query_text;
pub mod regression;
pub mod report;
pub mod rows;
pub mod sample;

/// Query Insights reports a finished query up to this many minutes later,
/// longer when many queries run at once.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/query-insights>
pub const INSIGHTS_DELAY_MINUTES: i64 = 15;

/// Query Insights keeps this many days.
pub const INSIGHTS_KEEP_DAYS: i64 = 30;
