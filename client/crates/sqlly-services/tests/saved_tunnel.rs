//! A connection holds only the id of its saved tunnel. Whatever writes to a
//! database must go through that tunnel or not connect at all: here the direct
//! address answers as well, and must never be contacted.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use sqlly_core::connection::{ProxyHop, ProxyKind, TransportChain, TunnelProfile};
use sqlly_core::saved_tunnel::install_tunnel_resolver;
use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::access_review::{
    CollectOptions, CollectTarget, DatabaseChoice, Notice, collect, server_address,
};
use sqlly_services::datacompare::proof::doubt::connection_key;
use sqlly_services::masked_copy::session::Session;
use sqlly_services::security_simulator::CancelToken;
use sqlly_services::transfer::sink::open_sink;
use uuid::Uuid;

/// Counts who connects, and hangs up.
async fn listen() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    (port, seen)
}

fn through(port: u16) -> TransportChain {
    TransportChain {
        proxy: Some(ProxyHop {
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port,
            username: None,
            password: None,
        }),
        ..TransportChain::default()
    }
}

/// One test, because the resolver is set for the whole process.
#[tokio::test]
async fn a_picked_connection_is_reached_through_its_saved_tunnel_or_not_at_all() {
    let (direct_port, direct) = listen().await;
    let (proxy_port, proxy) = listen().await;
    let tunnel = Uuid::new_v4();
    let mut target = ConnectionProfile::sql_login(
        "target",
        "127.0.0.1",
        "me",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "pw".into(),
        },
    );
    target.port = direct_port;
    target.database = Some("dev".into());
    target.timeout_seconds = 5;

    for database_type in [
        DatabaseType::SqlServer,
        DatabaseType::Postgres,
        DatabaseType::MySql,
    ] {
        // Without a tunnel nothing changes.
        target.database_type = database_type;
        target.tunnel_profile = None;
        let before = direct.load(Ordering::SeqCst);
        assert!(open_sink(&target).await.is_err());
        assert!(Session::open(&target).await.is_err());
        assert!(
            direct.load(Ordering::SeqCst) >= before + 2,
            "{database_type:?}"
        );
    }
    let direct_before = direct.load(Ordering::SeqCst);

    target.tunnel_profile = Some(tunnel);
    let refused = async |target: &ConnectionProfile, why: &str| {
        for error in [
            open_sink(target).await.err().map(|e| e.to_string()),
            Session::open(target).await.err().map(|e| e.to_string()),
        ] {
            let error = error.unwrap_or_default();
            assert!(error.contains("saved tunnel"), "{why}: {error}");
        }
    };
    refused(&target, "nobody can look it up").await;
    install_tunnel_resolver(Arc::new(|_| Ok(None)));
    refused(&target, "it was deleted").await;
    assert_eq!(proxy.load(Ordering::SeqCst), 0);

    install_tunnel_resolver(Arc::new(move |id| {
        Ok((id == tunnel).then(|| TunnelProfile {
            id,
            name: "bastion".into(),
            chain: through(proxy_port),
        }))
    }));
    for database_type in [
        DatabaseType::SqlServer,
        DatabaseType::Postgres,
        DatabaseType::MySql,
    ] {
        target.database_type = database_type;
        let before = proxy.load(Ordering::SeqCst);
        assert!(open_sink(&target).await.is_err());
        assert!(Session::open(&target).await.is_err());
        assert!(
            proxy.load(Ordering::SeqCst) >= before + 2,
            "{database_type:?}"
        );

        let before = proxy.load(Ordering::SeqCst);
        // A copy of the hops on the connection may be older than the saved tunnel.
        let mut stale = target.clone();
        stale.transport = through(1);
        let review = collect(
            sqlly_services::Services::new().queries.as_ref(),
            &[CollectTarget {
                profile: stale,
                databases: DatabaseChoice::All,
            }],
            &CollectOptions::default(),
            &CancelToken::new(),
            &|_| {},
        )
        .await
        .expect("a review that says the server could not be read");
        assert!(proxy.load(Ordering::SeqCst) > before, "{database_type:?}");
        assert!(review.is_incomplete());
        assert_eq!(
            review.servers[0].address,
            format!("127.0.0.1:{direct_port} via proxy 127.0.0.1:{proxy_port}")
        );
    }
    assert_eq!(
        direct.load(Ordering::SeqCst),
        direct_before,
        "the direct address was contacted"
    );

    // An accepted point does not follow the connection to another server.
    let accepted = connection_key(&target);
    let reviewed = server_address(&target);
    assert_eq!(accepted, connection_key(&target));
    install_tunnel_resolver(Arc::new(|id| {
        Ok(Some(TunnelProfile {
            id,
            name: "bastion".into(),
            chain: through(1),
        }))
    }));
    assert_ne!(accepted, connection_key(&target));
    assert_ne!(reviewed, server_address(&target));

    // Edited after the review began: the new way is never taken.
    let before = proxy.load(Ordering::SeqCst);
    let review = collect(
        sqlly_services::Services::new().queries.as_ref(),
        &[CollectTarget {
            profile: target.clone(),
            databases: DatabaseChoice::All,
        }],
        &CollectOptions::default(),
        &CancelToken::new(),
        &|_| {
            install_tunnel_resolver(Arc::new(move |id| {
                Ok(Some(TunnelProfile {
                    id,
                    name: "bastion".into(),
                    chain: through(proxy_port),
                }))
            }));
        },
    )
    .await
    .expect("a review that says why the server was not read");
    assert_eq!(proxy.load(Ordering::SeqCst), before);
    assert!(review.is_incomplete());
    assert_eq!(review.scopes[0].reasons, [Notice::TunnelChanged]);
}
