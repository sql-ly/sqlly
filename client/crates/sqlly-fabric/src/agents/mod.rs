//! Fabric data agents, Fabric MCP servers and AI cost.
//!
//! Everything a remote server returns is text to show. Nothing in this
//! module turns a reply into another call: a tool runs only with an
//! [`approval::ApprovedCall`], and only a user's answer makes one.

pub mod approval;
pub mod cost;
pub mod data_agents;
pub mod mcp;
pub mod mcp_wire;
pub mod sample;
pub mod servers;
