//! Types shared by the `sqlly-cli mcp` server and the app's Settings ▸ AI ▸ MCP
//! pane: the server policy file, the read-only view of connections.json the
//! server needs, result windowing, and write/open proposals the app consumes.

pub mod app_commands;
pub mod audit;
pub mod ddl_impact;
pub mod diff;
pub mod er_diagram;
pub mod heartbeat;
pub mod lineage;
pub mod migration;
pub mod pii;
pub mod plan_advisor;
pub mod policy;
pub mod profile;
pub mod proposals;
pub mod rate_limit;
pub mod replay;
pub mod server_activity;
pub mod sql_intel;
pub mod store_view;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod table_lists_tests;
// Most of it serves the host, which the browser build does not have.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub mod table_policy;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
mod table_reader;
pub mod windowing;

#[cfg(not(target_arch = "wasm32"))]
pub mod agent_database;
#[cfg(not(target_arch = "wasm32"))]
pub mod break_glass;
#[cfg(not(target_arch = "wasm32"))]
pub mod broker;
mod clickhouse_engines;
#[cfg(not(target_arch = "wasm32"))]
mod explore;
#[cfg(not(target_arch = "wasm32"))]
pub mod host;
#[cfg(not(target_arch = "wasm32"))]
pub mod installer;
#[cfg(not(target_arch = "wasm32"))]
mod investigate;
#[cfg(not(target_arch = "wasm32"))]
mod kusto;
#[cfg(not(target_arch = "wasm32"))]
mod lance;
#[cfg(not(target_arch = "wasm32"))]
pub mod local_api;
#[cfg(not(target_arch = "wasm32"))]
mod memory;
#[cfg(not(target_arch = "wasm32"))]
pub mod presence;
#[cfg(not(target_arch = "wasm32"))]
pub mod rules;
#[cfg(not(target_arch = "wasm32"))]
pub mod saved_resources;
#[cfg(not(target_arch = "wasm32"))]
mod schema_model;
#[cfg(not(target_arch = "wasm32"))]
pub mod simulate;
#[cfg(not(target_arch = "wasm32"))]
pub mod table_access;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod table_catalog;
#[cfg(not(target_arch = "wasm32"))]
pub mod workspace;

#[cfg(not(target_arch = "wasm32"))]
pub use explore::ConnectionFilter;
#[cfg(not(target_arch = "wasm32"))]
pub use investigate::{ChangeQuestion, Trace};
#[cfg(not(target_arch = "wasm32"))]
pub use lance::{
    LanceDiagnoseHit, LanceDiagnoseMissInput, LanceDiagnoseMissResult, LanceMissError,
    diagnose_lance_miss,
};
