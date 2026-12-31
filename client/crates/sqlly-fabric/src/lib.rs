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
//! analytics endpoint's metadata, and the changes described by a
//! [`write_plan::WritePlan`]. Both are sent only when the user asks.

pub mod access;
pub mod access_export;
pub mod agents;
pub mod bpa;
pub mod capacity;
pub mod capacity_metrics;
pub mod clustering_advisor;
pub mod column_lineage;
pub mod connections;
pub mod cross_env;
pub mod definition;
pub mod delta_log;
pub mod deployment;
pub mod devops;
pub mod direct_lake;
pub mod direct_lake_framing;
pub mod discover;
pub mod drift;
pub mod duckdb_onelake;
pub mod effective_access;
pub mod endpoint;
pub mod env_drift;
pub mod evidence;
pub mod export;
pub mod freshness_sla;
pub mod git_diff;
pub mod git_ops;
pub mod governance;
pub mod hotspots;
pub mod insights;
pub mod jobs;
pub mod kql_ops;
pub mod lineage;
pub mod maintenance_planner;
pub mod model;
pub mod models;
pub mod monitor;
pub mod onelake;
pub mod onelake_files;
pub mod onelake_ops;
pub mod pipeline_dag;
pub mod plane;
pub mod preflight;
pub mod refresh;
pub mod rest;
pub mod rest_ops;
pub mod run_history;
pub mod run_ops;
pub mod sample;
pub mod sample_access;
pub mod sample_delta;
pub mod schedule_optimizer;
pub mod schedules;
pub mod schema;
pub mod schema_evolution;
pub mod search;
pub mod snapshot;
pub mod storage_breakdown;
pub mod surface_export;
pub mod table_health;
pub mod tenant_drift;
pub mod tenant_governance;
#[cfg(test)]
pub(crate) mod test_support;
pub mod time_travel;
pub mod tmdl_explorer;
pub mod var_matrix;
pub mod vertipaq;
pub mod workspace_meta;
pub mod write_plan;

pub use model::*;
