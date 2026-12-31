//! Capacity state, prices, chargeback and cost estimates.
//!
//! Money rules every module here follows:
//! - Prices come from the Azure Retail Prices API ([`retail`]) or from the
//!   user. None is built in.
//! - Rates, allowances and thresholds that Microsoft documents are
//!   [`facts::Figure`]s: the value, the page it was read from and the date.
//! - An amount is either a share of a capacity that is paid for anyway or an
//!   extra charge, and the type or field name says which.

pub mod advisory;
pub mod arm;
pub mod chargeback;
pub mod cost;
pub mod estimate;
pub mod facts;
pub mod health;
pub mod kql;
pub mod on_demand;
pub mod overage;
pub mod price;
pub mod retail;
pub mod sample;
pub mod sku;
pub mod table;
