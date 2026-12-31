//! Warehouse schema tools behind the Fabric Studio Schema section: reading
//! and scripting a warehouse, comparing two, dependencies, relationships,
//! local descriptions, data checks, load statements, SQL projects and the
//! move from SQL Server or Synapse.
//!
//! Everything here is text in, text out. Nothing runs a statement.

pub mod catalog;
pub mod checks;
pub mod compare;
pub mod depends;
pub mod migrate;
pub mod movement;
pub mod notes;
pub mod parse;
pub mod project;
pub mod relations;
pub mod samples;
pub mod script;
pub mod token;
