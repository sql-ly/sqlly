//! Object-store and managed LanceDB opens.
//!
//! The offline tests drive the real SDK against a closed local port, so the
//! error path, classification and redaction are exercised end to end
//! without a network service. The `live_*` tests are `#[ignore]` and run
//! only when the environment names a real or emulated service:
//!
//! - S3 / S3-compatible (MinIO etc.): `SQLLY_LANCE_S3_URI` (an `s3://` LanceDB
//!   directory or `.lance` dataset), optional `SQLLY_LANCE_S3_ENDPOINT`,
//!   `SQLLY_LANCE_S3_REGION`, `SQLLY_LANCE_S3_ACCESS_KEY_ID` +
//!   `SQLLY_LANCE_S3_SECRET_ACCESS_KEY` (ambient chain otherwise) and
//!   `SQLLY_LANCE_S3_ALLOW_HTTP=1` for a plain-HTTP emulator.
//! - Managed LanceDB (preview): `SQLLY_LANCE_MANAGED_URI` (`db://…`),
//!   `SQLLY_LANCE_MANAGED_API_KEY`, `SQLLY_LANCE_MANAGED_REGION`, optional
//!   `SQLLY_LANCE_MANAGED_HOST` (an Enterprise / private host override) and
//!   `SQLLY_LANCE_MANAGED_CA_FILE` (a PEM trust root for a private CA).
//!   `SQLLY_LANCE_MANAGED_LOOPBACK_HTTP=1` lets the host be a plain-HTTP
//!   loopback URL through the test-only open path; saved profiles cannot do
//!   that. To run against the open-source LanceDB REST server on this
//!   machine, start `cargo run -p sqlly-lance --example managed-rest-server`
//!   in one terminal and paste the environment line it prints before the
//!   command below in another. (`tests/managed_rest.rs` already covers that
//!   server offline on every run.)
//!
//! `cargo test -p sqlly-lance --test remote -- --ignored`

use std::time::Duration;

use sqlly_lance::remote::{
    ManagedOptions, ManagedTls, ObjectStoreCredentials, ObjectStoreOptions, RemoteAccess,
    RemoteFailure, RemoteOpenRequest, RemoteVerification, parse_remote_uri,
};
use sqlly_lance::{
    CapabilityKind, CapabilityState, ConnectionKind, LanceAdapter, LanceError, TablePageRequest,
};
use tokio_util::sync::CancellationToken;

const MARKER_SECRET: &str = "wJalrXUtnFEMI-K7MDENG-sqlly-marker-secret";

fn closed_local_endpoint() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

fn static_key_options(endpoint: String) -> ObjectStoreOptions {
    ObjectStoreOptions {
        region: Some("us-east-1".into()),
        endpoint: Some(endpoint),
        allow_http: true,
        credentials: ObjectStoreCredentials::AwsAccessKey {
            access_key_id: concat!("AKIA", "IOSFODNN7EXAMPLE").into(),
            secret_access_key: MARKER_SECRET.into(),
            session_token: Some(format!("{MARKER_SECRET}-token").into()),
        },
        connect_timeout: Some(Duration::from_secs(2)),
        ..Default::default()
    }
}

fn assert_secret_free(error: &LanceError) {
    let display = error.to_string();
    let debug = format!("{error:?}");
    let mut chain = String::new();
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        chain.push_str(&current.to_string());
        source = current.source();
    }
    for text in [&display, &debug, &chain] {
        assert!(!text.contains(MARKER_SECRET), "secret leaked: {text}");
    }
}

async fn open_with_timeout(request: RemoteOpenRequest) -> Result<LanceAdapter, LanceError> {
    tokio::time::timeout(
        Duration::from_secs(120),
        LanceAdapter::open_remote(request, &CancellationToken::new()),
    )
    .await
    .expect("a refused connection must fail within the bounded retry window")
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_lancedb_directory_fails_typed_and_secret_free() {
    let request = RemoteOpenRequest {
        location: parse_remote_uri("s3://sqlly-test-bucket/db").unwrap(),
        kind: ConnectionKind::Auto,
        access: RemoteAccess::ObjectStore(static_key_options(closed_local_endpoint())),
    };
    let error = match open_with_timeout(request).await {
        Ok(_) => panic!("a closed port cannot serve a LanceDB directory"),
        Err(error) => error,
    };
    eprintln!("{error}");
    assert_secret_free(&error);
    match &error {
        LanceError::Remote { failure, .. } => {
            assert!(matches!(failure, RemoteFailure::Network), "{error}")
        }
        other => panic!("expected a typed remote error, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_raw_dataset_fails_typed_and_secret_free() {
    let request = RemoteOpenRequest {
        location: parse_remote_uri("s3://sqlly-test-bucket/data/vectors.lance").unwrap(),
        kind: ConnectionKind::Auto,
        access: RemoteAccess::ObjectStore(static_key_options(closed_local_endpoint())),
    };
    let error = match open_with_timeout(request).await {
        Ok(_) => panic!("a closed port cannot serve a dataset"),
        Err(error) => error,
    };
    eprintln!("{error}");
    assert_secret_free(&error);
    assert!(matches!(error, LanceError::Remote { .. }), "{error:?}");
}

#[tokio::test]
async fn cancelled_opens_stop_before_any_request() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    for location in [
        "s3://sqlly-test-bucket/db",
        "s3://sqlly-test-bucket/t.lance",
    ] {
        let request = RemoteOpenRequest {
            location: parse_remote_uri(location).unwrap(),
            kind: ConnectionKind::Auto,
            access: RemoteAccess::ObjectStore(static_key_options(closed_local_endpoint())),
        };
        let result = LanceAdapter::open_remote(request, &cancellation).await;
        assert!(matches!(result, Err(LanceError::Cancelled)));
    }
    let managed = RemoteOpenRequest {
        location: parse_remote_uri("db://sqlly-test").unwrap(),
        kind: ConnectionKind::Auto,
        access: RemoteAccess::Managed(ManagedOptions {
            api_key: MARKER_SECRET.into(),
            region: "us-east-1".into(),
            host_override: None,
            tls: ManagedTls::default(),
            timeout: None,
        }),
    };
    assert!(matches!(
        LanceAdapter::open_remote(managed, &cancellation).await,
        Err(LanceError::Cancelled)
    ));
}

#[tokio::test]
async fn invalid_settings_are_rejected_before_any_network_call() {
    let mut options = static_key_options("http://127.0.0.1:9".into());
    options.allow_http = false;
    let error = LanceAdapter::open_remote(
        RemoteOpenRequest {
            location: parse_remote_uri("s3://sqlly-test-bucket/db").unwrap(),
            kind: ConnectionKind::Auto,
            access: RemoteAccess::ObjectStore(options),
        },
        &CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(error, LanceError::InvalidInput { .. }),
        "{error:?}"
    );
    assert_secret_free(&error);

    let error = LanceAdapter::open_remote(
        RemoteOpenRequest {
            location: parse_remote_uri("s3://sqlly-test-bucket/db").unwrap(),
            kind: ConnectionKind::RawLance,
            access: RemoteAccess::ObjectStore(ObjectStoreOptions::default()),
        },
        &CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains(".lance"), "{error}");

    let error = LanceAdapter::open_remote(
        RemoteOpenRequest {
            location: parse_remote_uri("db://").unwrap(),
            kind: ConnectionKind::Auto,
            access: RemoteAccess::Managed(ManagedOptions {
                api_key: MARKER_SECRET.into(),
                region: "us-east-1".into(),
                host_override: None,
                tls: ManagedTls::default(),
                timeout: None,
            }),
        },
        &CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains("host override"), "{error}");
    assert_secret_free(&error);
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs SQLLY_LANCE_S3_URI and an S3 or S3-compatible service"]
async fn live_s3_open_lists_read_only_and_rejects_bad_secrets() {
    let Some(uri) = env("SQLLY_LANCE_S3_URI") else {
        eprintln!("SQLLY_LANCE_S3_URI is not set; skipping");
        return;
    };
    let credentials = match (
        env("SQLLY_LANCE_S3_ACCESS_KEY_ID"),
        env("SQLLY_LANCE_S3_SECRET_ACCESS_KEY"),
    ) {
        (Some(access_key_id), Some(secret)) => ObjectStoreCredentials::AwsAccessKey {
            access_key_id,
            secret_access_key: secret.into(),
            session_token: None,
        },
        _ => ObjectStoreCredentials::Ambient,
    };
    let options = ObjectStoreOptions {
        region: env("SQLLY_LANCE_S3_REGION"),
        endpoint: env("SQLLY_LANCE_S3_ENDPOINT"),
        allow_http: env("SQLLY_LANCE_S3_ALLOW_HTTP").is_some(),
        credentials: credentials.clone(),
        connect_timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };
    let location = parse_remote_uri(&uri).unwrap();
    let cancellation = CancellationToken::new();
    let adapter = LanceAdapter::open_remote(
        RemoteOpenRequest {
            location: location.clone(),
            kind: ConnectionKind::Auto,
            access: RemoteAccess::ObjectStore(options.clone()),
        },
        &cancellation,
    )
    .await
    .unwrap();
    let info = adapter.info().remote.clone().unwrap();
    assert_eq!(info.verification, RemoteVerification::Verified);
    assert!(!adapter.is_writable());
    assert_eq!(
        adapter
            .capabilities()
            .get(CapabilityKind::Mutations)
            .unwrap()
            .state,
        CapabilityState::Unsupported
    );
    let page = adapter
        .list_tables(TablePageRequest::default(), &cancellation)
        .await
        .unwrap();
    eprintln!("{} tables as {}", page.tables.len(), info.principal);
    // Opening a table re-reads its dataset; on an S3-compatible endpoint it
    // must keep the connection's sign-in and endpoint (the overview used to
    // reopen the bare URI and fail with "open table dataset").
    if let Some(first) = page.tables.first() {
        let overview = adapter
            .describe_table(&first.name, None, &cancellation)
            .await
            .unwrap_or_else(|error| panic!("describe {}: {error}", first.name));
        eprintln!(
            "{}: {:?} rows at version {}",
            overview.table, overview.rows, overview.resolved_version
        );
    }

    if let ObjectStoreCredentials::AwsAccessKey { access_key_id, .. } = credentials {
        let bad = ObjectStoreOptions {
            credentials: ObjectStoreCredentials::AwsAccessKey {
                access_key_id,
                secret_access_key: MARKER_SECRET.into(),
                session_token: None,
            },
            ..options
        };
        let error = LanceAdapter::open_remote(
            RemoteOpenRequest {
                location,
                kind: ConnectionKind::Auto,
                access: RemoteAccess::ObjectStore(bad),
            },
            &cancellation,
        )
        .await
        .err()
        .expect("a wrong secret must be rejected");
        assert_secret_free(&error);
        assert!(
            matches!(
                error,
                LanceError::Remote {
                    failure: RemoteFailure::Authentication | RemoteFailure::PermissionDenied,
                    ..
                }
            ),
            "{error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs SQLLY_LANCE_MANAGED_URI / _API_KEY / _REGION and a managed LanceDB deployment"]
async fn live_managed_open_negotiates_capabilities() {
    let (Some(uri), Some(api_key), Some(region)) = (
        env("SQLLY_LANCE_MANAGED_URI"),
        env("SQLLY_LANCE_MANAGED_API_KEY"),
        env("SQLLY_LANCE_MANAGED_REGION"),
    ) else {
        eprintln!("managed LanceDB environment is not set; skipping");
        return;
    };
    let cancellation = CancellationToken::new();
    let request = RemoteOpenRequest {
        location: parse_remote_uri(&uri).unwrap(),
        kind: ConnectionKind::Auto,
        access: RemoteAccess::Managed(ManagedOptions {
            api_key: api_key.into(),
            region,
            host_override: env("SQLLY_LANCE_MANAGED_HOST"),
            tls: ManagedTls {
                ca_file: env("SQLLY_LANCE_MANAGED_CA_FILE").map(Into::into),
                ..ManagedTls::default()
            },
            timeout: Some(Duration::from_secs(10)),
        }),
    };
    let adapter = if env("SQLLY_LANCE_MANAGED_LOOPBACK_HTTP").is_some() {
        LanceAdapter::open_managed_over_loopback_http_for_tests(request, &cancellation).await
    } else {
        LanceAdapter::open_remote(request, &cancellation).await
    }
    .unwrap();
    let info = adapter.info().remote.clone().unwrap();
    assert!(matches!(
        info.verification,
        RemoteVerification::Preview { .. }
    ));
    assert_eq!(
        adapter
            .capabilities()
            .get(CapabilityKind::IndexMaintenance)
            .unwrap()
            .state,
        CapabilityState::ServerManaged
    );
    eprintln!("server: {:?}", info.server);
    let page = adapter
        .list_tables(TablePageRequest::default(), &cancellation)
        .await
        .unwrap();
    eprintln!("{} tables", page.tables.len());
    if let Some(first) = page.tables.first() {
        let overview = adapter
            .describe_table(&first.name, None, &cancellation)
            .await
            .unwrap();
        eprintln!(
            "{}: {:?} rows at version {}",
            overview.table, overview.rows, overview.resolved_version
        );
        let versions = adapter.versions(&first.name, &cancellation).await.unwrap();
        assert!(!versions.versions.is_empty());
    }
}
