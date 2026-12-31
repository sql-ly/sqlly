//! Sends bursts of parallel reads to a cluster the way a dashboard does, each
//! burst on new connections, and prints the slow and failed ones.
//!
//! `KUSTO_URI=… KTOK=… KDB=… cargo run -p sqlly-engines --example kusto_burst -- <bursts> <reads>`

use std::time::Instant;

use sqlly_engines::kusto;

#[tokio::main]
async fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    let mut numbers = std::env::args()
        .skip(1)
        .filter_map(|n| n.parse::<u64>().ok());
    let bursts = numbers.next().unwrap_or(10);
    let reads = numbers.next().unwrap_or(8);
    let mut times = Vec::new();
    for burst in 0..bursts {
        let began = Instant::now();
        let mut profile = kusto::profile_for(
            "burst",
            &var("KUSTO_URI"),
            Some(&var("KDB")),
            Some(&var("KTOK")),
        );
        // HTTP clients are kept per timeout: another one means new connections.
        profile.timeout_seconds = 30 + burst;
        let mut running = tokio::task::JoinSet::new();
        for read in 0..reads {
            let profile = profile.clone();
            running.spawn(async move {
                let started = Instant::now();
                let text = format!("print burst = {burst}, read = {read}");
                let work = async {
                    let client = kusto::open_client(&profile).await?;
                    kusto::collect_on_client(&client, &text).await.map(|_| ())
                };
                let late = async {
                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                    println!("burst {burst} read {read}: no answer after 15 s");
                    std::future::pending::<()>().await;
                };
                let outcome = tokio::select! {
                    outcome = work => outcome,
                    () = late => Ok(()),
                };
                (read, started.elapsed().as_secs_f64(), outcome.err())
            });
        }
        while let Some(Ok((read, seconds, error))) = running.join_next().await {
            if seconds > 2.0 || error.is_some() {
                let error = error.map_or_else(|| "ok".to_string(), |e| e.to_string());
                println!("burst {burst} read {read}: {seconds:.1} s, {error}");
            }
            times.push(seconds);
        }
        let seconds = began.elapsed().as_secs_f64();
        if seconds > 2.0 {
            println!("burst {burst} took {seconds:.1} s");
        }
    }
    times.sort_by(f64::total_cmp);
    if let (Some(median), Some(longest)) = (times.get(times.len() / 2), times.last()) {
        println!(
            "{} reads, median {median:.2} s, longest {longest:.1} s",
            times.len()
        );
    }
}
