//! Run the open-source LanceDB REST server locally, seeded with the managed
//! test tables, for the ignored live managed test in `tests/remote.rs`:
//!
//! ```text
//! cargo run -p sqlly-lance --example managed-rest-server [port]
//! ```
//!
//! It prints the `http://127.0.0.1:<port>` URL to use as
//! `SQLLY_LANCE_MANAGED_HOST` and serves until interrupted. Tables are kept
//! in a temp dir that is removed on a clean exit.

#[path = "../tests/managed_support/mod.rs"]
mod managed_support;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let port = std::env::args()
        .nth(1)
        .map(|value| value.parse::<u16>().expect("port must be a number"))
        .unwrap_or(0);
    let server = managed_support::RestServer::start(port).await;
    managed_support::seed(&server.url).await;
    println!(
        "LanceDB REST server (open source) listening on {}",
        server.url
    );
    println!(
        "SQLLY_LANCE_MANAGED_URI=db://sqlly-test SQLLY_LANCE_MANAGED_API_KEY={} \
         SQLLY_LANCE_MANAGED_REGION=us-east-1 SQLLY_LANCE_MANAGED_HOST={} \
         SQLLY_LANCE_MANAGED_LOOPBACK_HTTP=1",
        managed_support::API_KEY,
        server.url
    );
    std::future::pending::<()>().await;
}
