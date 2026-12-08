//! Live PostgreSQL (SQL/PGQ on 19+, Apache AGE) graph tests (feature 17 engine slice). Opt-in through
//! `SQLLY_GRAPH_PG_URL`; every test skips silently when it is absent, so a plain
//! `cargo test` on a developer Mac never touches a server. The VM stage
//! runs them against the `sqlly-graph-*` docker containers, e.g.
//! `SQLLY_GRAPH_PG_URL=… cargo test -p sqlly-engines --test graph_pg_live`.
//!
//! Owner: see `docs/graph/ownership.md`. Replace the placeholder with
//! tests that load graphs through `sqlly_intel::graph::graph_engine(…)`'s
//! catalog queries, run generated expand/stats/index-advice SQL, and extract
//! results with `sqlly_intel::graph::extract_graph`.

#![cfg(not(target_arch = "wasm32"))]

fn live_target() -> Option<String> {
    std::env::var("SQLLY_GRAPH_PG_URL")
        .ok()
        .filter(|v| !v.is_empty())
}

#[test]
fn live_graph_placeholder() {
    let Some(_target) = live_target() else {
        return;
    };
}
