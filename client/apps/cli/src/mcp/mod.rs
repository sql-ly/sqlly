//! `sqlly-cli mcp`: stdio and Streamable HTTP/SSE MCP server. Headless peer of
//! `engine` (ADR-018 tier two) that calls in-process `sqlly_services::Services`
//! directly.

pub mod doctor;
mod fabric;
pub mod http;
pub mod replay_cmd;
mod server;
mod tools;

/// Lets the engines look up saved tunnels in the connections this server
/// reads. Read again each time: the server runs on while the app edits them.
pub fn install_tunnel_resolver() {
    use sqlly_core::saved_tunnel;
    saved_tunnel::install_tunnel_resolver(std::sync::Arc::new(|id| {
        let store = sqlly_services::mcp::store_view::StoreView::load()
            .map_err(|_| saved_tunnel::unreadable_tunnel())?;
        Ok(store.tunnel_profiles.into_iter().find(|t| t.id == id))
    }));
}

pub use http::{run_agents, run_http};
pub use server::run;
