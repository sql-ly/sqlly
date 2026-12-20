//! SQLLY Fabric Studio core.
//!
//! Pure, tested logic behind the Fabric Studio workbench: the inventory
//! model, a transport-agnostic Fabric REST client (pagination, long-running
//! operations, throttling), safe item-definition decoding, the endpoint
//! schema drift classifier, workspace snapshots and diffs, evidence-labeled
//! lineage, job runs, workspace access and connections, inventory export,
//! a read-only OneLake client with bounded Delta log replay and table health,
//! and a labeled synthetic sample tenant.
//!
//! Every call is a read except [`refresh`], which asks Fabric to sync a SQL
//! analytics endpoint's metadata, and only when the user clicks.

pub mod access;
pub mod access_export;
pub mod connections;
pub mod cross_env;
pub mod definition;
pub mod delta_log;
pub mod deployment;
pub mod direct_lake;
pub mod drift;
pub mod endpoint;
pub mod evidence;
pub mod export;
pub mod hotspots;
pub mod insights;
pub mod jobs;
pub mod lineage;
pub mod model;
pub mod onelake;
pub mod preflight;
pub mod refresh;
pub mod rest;
pub mod run_history;
pub mod sample;
pub mod sample_access;
pub mod sample_delta;
pub mod schedules;
pub mod search;
pub mod snapshot;
pub mod surface_export;
pub mod table_health;
#[cfg(test)]
pub(crate) mod test_support;
pub mod time_travel;
pub mod workspace_meta;

pub use model::*;
