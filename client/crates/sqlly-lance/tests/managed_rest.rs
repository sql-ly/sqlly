//! Managed LanceDB (`db://`) end to end against the open-source LanceDB REST
//! server: `lance-namespace-impls`' `RestAdapter` over a directory namespace
//! in a temp dir, listening on a loopback port the OS picks. The seed data is
//! written through the same `db://` REST client, then SQLLY's managed open
//! path, reads, searches and capability gating are exercised over HTTP.
//!
//! This is the open-source server, not LanceDB Cloud or Enterprise: it does
//! not answer the server-info call, its tables live on local disk, and it
//! needs one describe-table shim (see `managed_support`).

mod managed_support;

use std::time::Duration;

use arrow_array::{Int64Array, RecordBatch};
use futures::TryStreamExt;
use managed_support::{API_KEY, ROWS, RestServer, seed};
use sqlly_lance::remote::{
    ManagedOptions, ManagedTls, RemoteAccess, RemoteOpenRequest, RemoteVerification,
    parse_remote_uri,
};
use sqlly_lance::search_modes::FullTextSearchRequest;
use sqlly_lance::{
    BackendKind, CapabilityKind, CapabilityState, CleanupRequest, CleanupRetention, ConnectionKind,
    DataSize, ExplainMode, ExplainRequest, ExplainTarget, LanceAdapter, LanceError, RowCount,
    ScanRequest, SearchMode, SearchRequest, SqlRequest, SqlTable, TablePageRequest,
};
use tokio_util::sync::CancellationToken;

fn managed_request(host: &str) -> RemoteOpenRequest {
    RemoteOpenRequest {
        location: parse_remote_uri("db://sqlly-test").unwrap(),
        kind: ConnectionKind::Auto,
        access: RemoteAccess::Managed(ManagedOptions {
            api_key: API_KEY.into(),
            region: "us-east-1".into(),
            host_override: Some(host.to_owned()),
            tls: ManagedTls::default(),
            timeout: Some(Duration::from_secs(10)),
        }),
    }
}

async fn open(url: &str) -> LanceAdapter {
    LanceAdapter::open_managed_over_loopback_http_for_tests(
        managed_request(url),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

fn i64_column(batches: &[RecordBatch], name: &str) -> Vec<i64> {
    batches
        .iter()
        .flat_map(|batch| {
            batch
                .column_by_name(name)
                .unwrap_or_else(|| panic!("column {name} missing"))
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .to_vec()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_open_reads_and_searches_against_the_oss_rest_server() {
    let server = RestServer::start(0).await;
    seed(&server.url).await;
    let cancellation = CancellationToken::new();
    let adapter = open(&server.url).await;

    // Connection test: read-only, preview-labeled, the open-source server
    // does not answer server info, the endpoint is reported as configured.
    let info = adapter.info().remote.clone().unwrap();
    assert_eq!(adapter.backend(), BackendKind::EmbeddedLanceDb);
    assert!(!adapter.is_writable());
    assert!(info.location.is_managed());
    assert_eq!(info.endpoint.as_deref(), Some(server.url.as_str()));
    assert_eq!(info.region.as_deref(), Some("us-east-1"));
    assert_eq!(info.server, None);
    match &info.verification {
        RemoteVerification::Preview { reason } => {
            assert!(
                reason.contains("open-source LanceDB REST server"),
                "{reason}"
            );
            assert!(reason.contains("LanceDB Cloud"), "{reason}");
        }
        other => panic!("managed must stay a preview: {other:?}"),
    }
    let state = |kind| adapter.capabilities().get(kind).unwrap().state;
    assert_eq!(
        state(CapabilityKind::TableDiscovery),
        CapabilityState::Supported
    );
    assert_eq!(
        state(CapabilityKind::Mutations),
        CapabilityState::Unsupported
    );
    assert_eq!(
        state(CapabilityKind::IndexMaintenance),
        CapabilityState::ServerManaged
    );
    assert_eq!(
        state(CapabilityKind::VersionCleanup),
        CapabilityState::ServerManaged
    );

    // Table list, one page at a time.
    let first = adapter
        .list_tables(
            TablePageRequest {
                limit: 1,
                start_after: None,
            },
            &cancellation,
        )
        .await
        .unwrap();
    assert_eq!(first.tables.len(), 1);
    assert_eq!(first.tables[0].name, "docs");
    let cursor = first.next_cursor.clone().expect("a second page");
    let second = adapter
        .list_tables(
            TablePageRequest {
                limit: 10,
                start_after: Some(cursor),
            },
            &cancellation,
        )
        .await
        .unwrap();
    let names: Vec<_> = second.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["notes"]);
    assert_eq!(second.next_cursor, None);

    // Schema and describe.
    let schema = adapter.schema("docs", None, &cancellation).await.unwrap();
    assert_eq!(schema.resolved_version, 3, "create, append, index");
    assert_eq!(schema.vector_candidates.len(), 1);
    assert_eq!(schema.vector_candidates[0].path, "vector");
    let overview = adapter
        .describe_table("docs", None, &cancellation)
        .await
        .unwrap();
    assert_eq!(overview.rows, RowCount::Exact(ROWS as u64));
    assert_eq!(overview.resolved_version, 3);
    assert_eq!(overview.index_count, Some(1));
    assert_eq!(overview.schema.arrow_schema.fields().len(), 4);
    // Everything comes from the server: the location is the db:// name, not
    // the server's storage path, which SQLLY must never open directly.
    assert_eq!(overview.storage_location, "db://sqlly-test/docs");
    assert_eq!(overview.fragment_count, Some(2));
    assert!(overview.last_updated.is_some());
    assert!(
        matches!(&overview.data_size, DataSize::Unknown { reason } if reason.contains("bytes")),
        "{:?}",
        overview.data_size
    );
    // An older version through the server too.
    let older = adapter
        .describe_table("docs", Some(1), &cancellation)
        .await
        .unwrap();
    assert_eq!(older.rows, RowCount::Exact((ROWS / 2) as u64));
    assert_eq!(older.resolved_version, 1);
    assert_eq!(
        older.fragment_count, None,
        "statistics describe the head only"
    );
    assert!(
        adapter
            .describe_table("missing", None, &cancellation)
            .await
            .is_err()
    );

    // Paging data read.
    let mut ids = Vec::new();
    for offset in [0usize, 15, 30] {
        let page = adapter
            .scan(
                ScanRequest {
                    projection: vec!["id".into(), "category".into()],
                    limit: 15,
                    offset,
                    ..ScanRequest::new("docs")
                },
                cancellation.clone(),
            )
            .await
            .unwrap();
        assert_eq!(page.schema.fields().len(), 2);
        let batches: Vec<RecordBatch> = page.stream.try_collect().await.unwrap();
        let page_ids = i64_column(&batches, "id");
        assert_eq!(page_ids.len(), if offset == 30 { 10 } else { 15 });
        ids.extend(page_ids);
    }
    ids.sort_unstable();
    assert_eq!(ids, (0..ROWS).collect::<Vec<_>>());
    let pinned = adapter
        .scan(
            ScanRequest {
                version: Some(1),
                limit: 100,
                ..ScanRequest::new("docs")
            },
            cancellation.clone(),
        )
        .await
        .unwrap();
    let batches: Vec<RecordBatch> = pinned.stream.try_collect().await.unwrap();
    assert_eq!(i64_column(&batches, "id").len(), (ROWS / 2) as usize);

    // Exact vector search: nearest to x = 12.2 is 12, then 13, 11.
    let mut search = SearchRequest::new("docs", "vector", vec![12.2, 0.0, 0.0, 1.0]);
    search.k = 3;
    let result = adapter
        .search(search.clone(), cancellation.clone())
        .await
        .unwrap();
    let batches: Vec<RecordBatch> = result.stream.try_collect().await.unwrap();
    assert_eq!(i64_column(&batches, "id"), [12, 13, 11]);
    assert!(result.schema.field_with_name("_distance").is_ok());

    // Approximate mode (no vector index: the server falls back to a flat
    // scan) searches without a plan: plans stay off for managed tables.
    let mut approximate = search.clone();
    approximate.mode = SearchMode::Approximate;
    let result = adapter
        .search(approximate, cancellation.clone())
        .await
        .unwrap();
    assert_eq!(result.provenance.execution_plan, None);
    let batches: Vec<RecordBatch> = result.stream.try_collect().await.unwrap();
    assert_eq!(i64_column(&batches, "id"), [12, 13, 11]);

    // Filtered vector search, pre- and post-filter.
    for prefilter in [true, false] {
        let mut filtered = search.clone();
        filtered.k = 2;
        filtered.filter = Some("category = 'odd'".into());
        filtered.prefilter = prefilter;
        let result = adapter
            .search(filtered, cancellation.clone())
            .await
            .unwrap();
        let batches: Vec<RecordBatch> = result.stream.try_collect().await.unwrap();
        let ids = i64_column(&batches, "id");
        assert!(!ids.is_empty(), "prefilter={prefilter}");
        assert!(ids.iter().all(|id| id % 2 == 1), "{ids:?}");
        if prefilter {
            assert_eq!(ids, [13, 11]);
        }
    }

    // Full-text search over the index created through the server.
    let mut text = FullTextSearchRequest::new("docs", "body", "pelican");
    text.k = 10;
    let result = adapter
        .search_full_text(text, cancellation.clone())
        .await
        .unwrap();
    let batches: Vec<RecordBatch> = result.stream.try_collect().await.unwrap();
    let mut hits = i64_column(&batches, "id");
    hits.sort_unstable();
    assert_eq!(hits, [7, 17, 27, 37]);

    // Indices and versions.
    let indexes = adapter.indexes("docs", None, &cancellation).await.unwrap();
    assert_eq!(indexes.indices.len(), 1);
    assert_eq!(indexes.indices[0].columns, ["body"]);
    let versions = adapter.versions("docs", &cancellation).await.unwrap();
    let mut numbers: Vec<u64> = versions.versions.iter().map(|v| v.version).collect();
    numbers.sort_unstable();
    assert_eq!(numbers, [1, 2, 3]);
    assert_eq!(versions.resolved_version, 3);

    // Gating that is documented for managed connections: SQL and query
    // plans stay off, server-side maintenance is the server's job.
    let sql = adapter
        .execute_sql(
            SqlRequest::new("SELECT count(*) FROM docs", vec![SqlTable::new("docs")]),
            cancellation.clone(),
        )
        .await
        .expect_err("SQL stays off for managed tables");
    assert!(
        matches!(sql, LanceError::UnsupportedOperation { .. }),
        "{sql:?}"
    );
    let explain = adapter
        .explain(
            ExplainRequest {
                target: ExplainTarget::Search(search),
                mode: ExplainMode::Plan,
                verbose: false,
            },
            &cancellation,
        )
        .await
        .expect_err("query plans stay off for managed tables");
    assert!(
        matches!(explain, LanceError::UnsupportedOperation { .. }),
        "{explain:?}"
    );
    let cleanup = adapter
        .plan_version_cleanup(
            CleanupRequest::new("docs", CleanupRetention::KeepLatest(1)),
            &cancellation,
        )
        .await
        .expect_err("version cleanup is the server's job");
    match &cleanup {
        LanceError::UnsupportedOperation { reason, .. } => {
            assert!(reason.contains("on the server"), "{reason}")
        }
        other => panic!("expected the server-managed refusal, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_profiles_stay_https_only_even_with_a_server_listening() {
    let server = RestServer::start(0).await;
    seed(&server.url).await;
    // The product path (saved profiles, the connection dialog) refuses the
    // plain-HTTP host before any request, even though it would answer.
    let error = LanceAdapter::open_remote(managed_request(&server.url), &CancellationToken::new())
        .await
        .err()
        .expect("http:// managed hosts are refused for profiles");
    assert!(
        matches!(error, LanceError::InvalidInput { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("http"), "{error}");
    // The test allowance is loopback only.
    let error = LanceAdapter::open_managed_over_loopback_http_for_tests(
        managed_request("http://lancedb.internal.example"),
        &CancellationToken::new(),
    )
    .await
    .err()
    .expect("non-loopback plain HTTP is refused even in tests");
    assert!(
        matches!(error, LanceError::InvalidInput { .. }),
        "{error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_errors_from_the_server_are_typed_and_key_free() {
    let server = RestServer::start(0).await;
    seed(&server.url).await;
    let adapter = open(&server.url).await;
    let cancellation = CancellationToken::new();
    let error = adapter
        .schema("does_not_exist", None, &cancellation)
        .await
        .expect_err("a missing table is an error");
    let text = adapter.describe_error(&error);
    assert!(!text.contains(API_KEY), "{text}");
    assert!(!format!("{error:?}").contains(API_KEY));
}
