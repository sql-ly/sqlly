//! `sqlly-cli mcp`: stdio and Streamable HTTP/SSE MCP server. Headless peer of
//! `engine` (ADR-018 tier two) that calls in-process `sqlly_services::Services`
//! directly.

pub mod doctor;
mod fabric;
pub mod http;
pub mod replay_cmd;
mod server;
mod tools;

pub use http::run_http;
pub use server::run;
