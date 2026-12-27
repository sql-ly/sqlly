//! Runs the mock report server on this machine for demos and GUI checks.
//!
//! `cargo run -p sqlly-ssrs --features mock --example mock_report_server -- 8099 [empty] [changed] [old]`

use sqlly_ssrs::ItemKind;
use sqlly_ssrs::mock::{MockOptions, MockServer, seed_demo};

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let port = arguments
        .first()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8099);
    let has = |word: &str| arguments.iter().any(|a| a == word);
    let options = MockOptions {
        power_bi: !has("old"),
        version: if has("old") {
            "14.0.601.20"
        } else {
            "15.0.1120.112"
        }
        .into(),
        ..MockOptions::default()
    };
    let (user, password) = (options.user.clone(), options.password.clone());
    let server = MockServer::start(port, options).await?;
    if !has("empty") {
        seed_demo(&mut server.lock());
    }
    // A server that has drifted: one report differs and some are missing.
    if has("changed") {
        let mut state = server.lock();
        state
            .items
            .retain(|path, _| !path.to_lowercase().starts_with("/finance/month end"));
        let path = "/Sales/Orders by Region";
        let older = state
            .get(path)
            .map(|report| {
                String::from_utf8_lossy(&report.content).replace("SUM(o.Total)", "COUNT(*)")
            })
            .unwrap_or_default();
        state.put(path, ItemKind::Report, older).description = "Totals per sales region".into();
    }
    println!(
        "mock report server: {} (user {user}, password {password})",
        server.url()
    );
    std::future::pending::<()>().await;
    Ok(())
}
