//! SQLLY Kusto Studio core.
//!
//! Pure, tested logic behind the Kusto Studio workbench and its CLI and MCP
//! counterparts: typed readers over management-command results, script
//! builders, and the math (cost, sizing, diffing) the panels show. Nothing
//! here sends a request; a caller runs the command text and hands the
//! resulting [`RawTable`] back.

#![forbid(unsafe_code)]

mod table;
pub mod text;

pub mod access;
pub mod activity;
pub mod assistant;
pub mod capacity;
pub mod cost;
pub mod cost_warnings;
pub mod dashboard;
pub mod entity_graph;
pub mod health;
pub mod history;
pub mod ingest_failures;
pub mod ingest_plan;
pub mod mapping;
pub mod metrics;
pub mod monitor;
pub mod operations;
pub mod policies;
pub mod posture;
pub mod recipes;
pub mod result_bundle;
pub mod saved_queries;
pub mod schema_diff;
pub mod schema_script;
pub mod table_profile;
pub mod time_views;
pub mod transforms;
pub mod workload_groups;
pub mod workspace_file;

pub use table::RawTable;
