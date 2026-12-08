//! A machine-wide proxy setting must not hijack a PostgreSQL dial. Only a
//! proxy hop configured on the connection's own transport chain may sit
//! between SQLly and the server. This file holds a single test because it
//! sets process environment variables.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use tokio::net::TcpListener;

/// Accept connections on a loopback port, count them, and hang up.
async fn counting_listener() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    (port, hits)
}

// https://github.com/OtterMind/Chat2DB/issues/1805
#[tokio::test]
async fn postgres_dials_the_server_directly_when_a_system_proxy_is_set() {
    let (server_port, server_hits) = counting_listener().await;
    let (proxy_port, proxy_hits) = counting_listener().await;
    let proxy = format!("http://127.0.0.1:{proxy_port}");
    let socks = format!("socks5://127.0.0.1:{proxy_port}");
    for (name, value) in [
        ("HTTP_PROXY", &proxy),
        ("HTTPS_PROXY", &proxy),
        ("ALL_PROXY", &socks),
        ("http_proxy", &proxy),
        ("https_proxy", &proxy),
        ("all_proxy", &socks),
    ] {
        // SAFETY: this test binary runs exactly one test, and nothing else
        // in the process reads or writes the environment concurrently.
        unsafe { std::env::set_var(name, value) };
    }

    let mut profile = ConnectionProfile::sql_login(
        "pg-behind-system-proxy",
        "127.0.0.1",
        "postgres",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "pw".into(),
        },
    );
    profile.database_type = DatabaseType::Postgres;
    profile.port = server_port;
    profile.encrypt = false;
    profile.timeout_seconds = 5;

    // The stand-in server hangs up, so the open fails; what matters is
    // where the connection went.
    let _ = sqlly_engines::pg::open_client(&profile).await;

    assert!(
        server_hits.load(Ordering::SeqCst) >= 1,
        "the server was never dialed"
    );
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "the system proxy intercepted a database connection"
    );
}
