//! Agent Hub: an identity for each AI agent that uses SQLLY over MCP.
//!
//! A key names one agent and carries its own scope. The scope is enforced in
//! [`AgentGate`], which stands between the MCP host and everything that reaches
//! a database: the host of a keyed session gets its query, catalog and
//! connection services from [`AgentGate::wrap`], so a tool cannot leave the
//! scope by forgetting a check. The connection's own rules still apply on top;
//! a key only narrows them.

pub mod activity;
pub mod clients;
pub mod endpoint;
mod functions;
pub mod gate;
pub mod key;
mod sql_scope;
mod sql_text;
pub mod store;
pub mod tools;
pub(crate) mod trail;
pub mod usage;
mod wrapped;

#[cfg(test)]
mod tests;

pub use gate::AgentGate;
pub use key::{AgentKey, AgentScope, ColumnRule, KeyStatus};
pub use store::{HubStore, KEY_ENV};
