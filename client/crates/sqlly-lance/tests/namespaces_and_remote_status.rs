#[allow(dead_code)]
mod common;
#[allow(dead_code)]
mod fixtures;
mod managed_support;

use std::sync::Arc;
use std::time::Duration;

use arrow_schema::{DataType, Field, Schema};
use fixtures::{batch, commit, fixture, read_only, writable};
use managed_support::{API_KEY, RestServer, seed};
use sqlly_lance::jobs::{CancelSemantics, RemoteMaintenanceState};
use sqlly_lance::remote::{
    ManagedOptions, ManagedTls, RemoteAccess, RemoteOpenRequest, parse_remote_uri,
    remote_maintenance_guidance,
};
use sqlly_lance::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_namespaces_list_create_table_listing_and_drop() {
    let fixture = fixture().await;
    let cancel = CancellationToken::new();
    let adapter = writable(&fixture, BackendKind::EmbeddedLanceDb).await;

    // Initially no child namespaces.
    let initial = adapter.list_namespaces(&[], &cancel).await.unwrap();
    assert!(
        initial.is_empty(),
        "expected no initial namespaces: {initial:?}"
    );

    // Create a top-level namespace and a nested namespace.
    adapter
        .create_namespace(&["analytics".to_owned()], &cancel)
        .await
        .unwrap();
    adapter
        .create_namespace(&["analytics".to_owned(), "staging".to_owned()], &cancel)
        .await
        .unwrap();

    let top = adapter.list_namespaces(&[], &cancel).await.unwrap();
    assert_eq!(top, vec!["analytics".to_owned()]);

    let nested = adapter
        .list_namespaces(&["analytics".to_owned()], &cancel)
        .await
        .unwrap();
    assert_eq!(nested, vec!["staging".to_owned()]);

    // Empty table listing in a fresh namespace.
    let empty_page = adapter
        .list_tables_in_namespace(
            &["analytics".to_owned()],
            TablePageRequest::default(),
            &cancel,
        )
        .await
        .unwrap();
    assert!(empty_page.tables.is_empty());

    // Create a table inside the namespace via lancedb and verify namespace-scoped listing & schema.
    let db = lancedb::connect(fixture.root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, true),
    ]));
    db.create_empty_table("events", schema)
        .namespace(vec!["analytics".to_owned()])
        .execute()
        .await
        .unwrap();

    let ns_tables = adapter
        .list_tables_in_namespace(
            &["analytics".to_owned()],
            TablePageRequest::default(),
            &cancel,
        )
        .await
        .unwrap();
    let ns_names: Vec<&str> = ns_tables.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(ns_names, vec!["events"]);

    let ns_schema = adapter
        .schema_in_namespace(&["analytics".to_owned()], "events", None, &cancel)
        .await
        .unwrap();
    assert_eq!(ns_schema.table, "events");
    assert_eq!(ns_schema.arrow_schema.fields().len(), 2);

    // Drop the empty nested namespace.
    adapter
        .drop_namespace(&["analytics".to_owned(), "staging".to_owned()], &cancel)
        .await
        .unwrap();
    let nested_after = adapter
        .list_namespaces(&["analytics".to_owned()], &cancel)
        .await
        .unwrap();
    assert!(nested_after.is_empty());

    // Read-only embedded adapter refuses namespace mutations.
    let ro = read_only(&fixture, BackendKind::EmbeddedLanceDb).await;
    assert!(matches!(
        ro.create_namespace(&["blocked".to_owned()], &cancel).await,
        Err(LanceError::MutationPermissionDenied { .. })
    ));
    assert!(matches!(
        ro.drop_namespace(&["analytics".to_owned()], &cancel).await,
        Err(LanceError::MutationPermissionDenied { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_lance_namespace_fallbacks_are_graceful() {
    let fixture = fixture().await;
    let cancel = CancellationToken::new();
    let adapter = writable(&fixture, BackendKind::RawLance).await;

    assert!(
        adapter
            .list_namespaces(&[], &cancel)
            .await
            .unwrap()
            .is_empty()
    );
    let ns_page = adapter
        .list_tables_in_namespace(&["any".to_owned()], TablePageRequest::default(), &cancel)
        .await
        .unwrap();
    assert!(ns_page.tables.is_empty());
    assert!(matches!(
        adapter.create_namespace(&["any".to_owned()], &cancel).await,
        Err(LanceError::UnsupportedOperation { .. })
    ));
    assert!(matches!(
        adapter.drop_namespace(&["any".to_owned()], &cancel).await,
        Err(LanceError::UnsupportedOperation { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_remote_maintenance_status_and_guidance() {
    let server = RestServer::start(0).await;
    seed(&server.url).await;
    let cancel = CancellationToken::new();

    let request = RemoteOpenRequest {
        location: parse_remote_uri("db://sqlly-test").unwrap(),
        kind: ConnectionKind::Auto,
        access: RemoteAccess::Managed(ManagedOptions {
            api_key: API_KEY.into(),
            region: "us-east-1".into(),
            host_override: Some(server.url.clone()),
            tls: ManagedTls::default(),
            timeout: Some(Duration::from_secs(10)),
        }),
    };
    let adapter = LanceAdapter::open_managed_over_loopback_http_for_tests(request, &cancel)
        .await
        .unwrap();

    // Managed connections report RemoteMayContinue cancel semantics.
    let (_target, cancel_semantics) = adapter.job_target("docs");
    assert_eq!(cancel_semantics, CancelSemantics::RemoteMayContinue);

    // Structured remote maintenance status on an existing managed table.
    let status = adapter
        .remote_maintenance_status("docs", &cancel)
        .await
        .unwrap();
    assert!(status.is_managed);
    assert!(status.compaction.server_managed);
    assert!(!status.indices.is_empty());
    assert!(
        status.guidance.contains("server") || status.guidance.contains("asynchronously"),
        "guidance should explain server-managed maintenance: {}",
        status.guidance
    );

    // Missing table on a managed connection returns structured Unavailable status, not an opaque error.
    let missing_status = adapter
        .remote_maintenance_status("does_not_exist", &cancel)
        .await
        .unwrap();
    assert!(missing_status.is_managed);
    assert!(matches!(
        missing_status.state,
        RemoteMaintenanceState::Unavailable { .. }
    ));

    // Guidance helper produces distinct messages for managed vs local connections.
    let managed_guidance = remote_maintenance_guidance(adapter.capabilities(), true);
    assert!(managed_guidance.contains("asynchronously"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_maintenance_status_detects_unindexed_rows_and_recovery() {
    let fixture = fixture().await;
    let cancel = CancellationToken::new();
    let adapter = writable(&fixture, BackendKind::RawLance).await;

    adapter
        .create_raw_index(
            "items",
            "id",
            Some("id_btree"),
            &IndexBuildSpec::BTree,
            &cancel,
        )
        .await
        .unwrap();

    // Append a row without refreshing the index -> IndexingInProgress.
    commit(
        &adapter,
        MutationIntent::append("items", vec![batch(&[99], &["unindexed"])]),
    )
    .await;

    let before = adapter
        .remote_maintenance_status("items", &cancel)
        .await
        .unwrap();
    assert!(!before.is_managed);
    assert!(matches!(
        before.state,
        RemoteMaintenanceState::IndexingInProgress { unindexed_rows } if unindexed_rows >= 1
    ));

    // Refresh index -> no longer IndexingInProgress.
    adapter
        .optimize_raw_indices("items", &["id_btree".to_owned()], false, &cancel)
        .await
        .unwrap();
    let after = adapter
        .remote_maintenance_status("items", &cancel)
        .await
        .unwrap();
    assert_eq!(after.state, RemoteMaintenanceState::Healthy);
}
