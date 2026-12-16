mod common;

use std::path::Path;

use arrow_array::{Float32Array, Int32Array, Int64Array, StringArray};
use common::{Fixture, Snapshot, audit, embedded_fixture, raw_fixture, snapshot};
use futures::{StreamExt, TryStreamExt};
use sqlly_lance::*;

fn registration(table: &str, alias: &str, version: Option<u64>) -> SqlTable {
    SqlTable {
        table: table.to_owned(),
        alias: Some(alias.to_owned()),
        version,
    }
}

async fn audited_batches(root: &Path, before: &Snapshot, stream: BatchStream) -> Vec<RecordBatch> {
    audit(root, before, async { stream.try_collect().await.unwrap() }).await
}

fn total_rows(batches: &[RecordBatch]) -> usize {
    batches.iter().map(RecordBatch::num_rows).sum()
}

fn int32_values(batches: &[RecordBatch], column: &str) -> Vec<i32> {
    batches
        .iter()
        .flat_map(|batch| {
            let column = batch
                .column_by_name(column)
                .unwrap()
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| column.value(row))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn int64_values(batches: &[RecordBatch], column: &str) -> Vec<i64> {
    batches
        .iter()
        .flat_map(|batch| {
            let column = batch
                .column_by_name(column)
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| column.value(row))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn string_values(batches: &[RecordBatch], column: &str) -> Vec<String> {
    batches
        .iter()
        .flat_map(|batch| {
            let column = batch
                .column_by_name(column)
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| column.value(row).to_owned())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn distances(batches: &[RecordBatch]) -> Vec<f32> {
    batches
        .iter()
        .flat_map(|batch| {
            let column = batch
                .column_by_name("_distance")
                .unwrap()
                .as_any()
                .downcast_ref::<Float32Array>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| column.value(row))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn scan_request(table: &str) -> ScanRequest {
    let mut request = ScanRequest::new(table);
    request.version = Some(1);
    request.limit = 2;
    request.offset = 1;
    request
}

fn search_request(table: &str) -> SearchRequest {
    let mut request = SearchRequest::new(table, "embedding", vec![0.9, 0.0]);
    request.version = Some(1);
    request.k = 4;
    request.projection = vec!["id".to_owned()];
    request
}

fn assert_schema(schema: &SchemaMetadata) {
    assert_eq!(schema.resolved_version, 1);
    assert_eq!(
        schema
            .arrow_schema
            .metadata()
            .get("fixture")
            .map(String::as_str),
        Some("sqlly-lance-integration")
    );
    let attributes = schema.arrow_schema.field_with_name("attributes").unwrap();
    let DataType::Struct(children) = attributes.data_type() else {
        panic!("attributes lost its nested Arrow type");
    };
    assert_eq!(children.len(), 2);
    assert!(matches!(
        schema
            .arrow_schema
            .field_with_name("payload")
            .unwrap()
            .data_type(),
        DataType::Binary
    ));
    let vector = schema
        .vector_candidates
        .iter()
        .find(|candidate| candidate.path == "embedding")
        .unwrap();
    assert_eq!(vector.dimensions, 2);
    assert_eq!(vector.element_type, DataType::Float32);
    assert_eq!(
        vector.metadata.get("embedding.model").map(String::as_str),
        Some("synthetic-test-v1")
    );
}

async fn assert_exact_search(adapter: &LanceAdapter, root: &Path, before: &Snapshot, table: &str) {
    let result = audit(
        root,
        before,
        adapter.search(search_request(table), CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.provenance.execution, SearchExecution::Exact);
    assert_eq!(result.provenance.run.tables[0].version, 1);
    assert_eq!(result.provenance.score.kind, ScoreKind::NativeDistance);
    assert!(result.provenance.score.smaller_is_better);
    let batches = audited_batches(root, before, result.stream).await;
    assert_eq!(int32_values(&batches, "id"), vec![2, 1, 4, 3]);
    let distances = distances(&batches);
    let expected = [0.01, 0.81, 4.41, 4.81];
    for (actual, expected) in distances.iter().zip(expected) {
        assert!((actual - expected).abs() < 0.0001, "{actual} != {expected}");
    }
}

async fn assert_approximate_search(
    adapter: &LanceAdapter,
    root: &Path,
    before: &Snapshot,
    table: &str,
) {
    let mut request = search_request(table);
    request.version = None;
    request.mode = SearchMode::Approximate;
    request.k = 2;
    let result = audit(
        root,
        before,
        adapter.search(request, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.provenance.execution, SearchExecution::Ann);
    assert!(result.provenance.execution_plan.is_some());
    assert_eq!(
        total_rows(&audited_batches(root, before, result.stream).await),
        2
    );
}

async fn assert_filter_semantics(
    adapter: &LanceAdapter,
    root: &Path,
    before: &Snapshot,
    table: &str,
) {
    let mut prefilter = search_request(table);
    prefilter.filter = Some("id > 1".to_owned());
    let result = audit(
        root,
        before,
        adapter.search(prefilter, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.provenance.filter, FilterSemantics::Prefilter);
    assert_eq!(
        int32_values(&audited_batches(root, before, result.stream).await, "id"),
        vec![2, 4, 3]
    );

    let mut postfilter = search_request(table);
    postfilter.filter = Some("id > 1".to_owned());
    postfilter.prefilter = false;
    postfilter.k = 2;
    let result = audit(
        root,
        before,
        adapter.search(postfilter, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.provenance.filter, FilterSemantics::Postfilter);
    assert_eq!(
        int32_values(&audited_batches(root, before, result.stream).await, "id"),
        vec![2]
    );
}

async fn assert_cancellation(adapter: &LanceAdapter, root: &Path, before: &Snapshot, table: &str) {
    let token = CancellationToken::new();
    audit(root, before, async {
        let result = adapter
            .scan(scan_request(table), token.clone())
            .await
            .unwrap();
        token.cancel();
        let mut stream = result.stream;
        let error = stream.next().await.unwrap().unwrap_err();
        assert!(matches!(error, LanceError::Cancelled));
        assert!(stream.next().await.is_none());
    })
    .await;

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = audit(
        root,
        before,
        adapter.list_tables(TablePageRequest::default(), &cancelled),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, LanceError::Cancelled));
}

async fn assert_invalid_search(
    adapter: &LanceAdapter,
    root: &Path,
    before: &Snapshot,
    table: &str,
) {
    let mut non_finite = search_request(table);
    non_finite.vector = vec![f32::NAN, 0.0];
    let error = audit(
        root,
        before,
        adapter.search(non_finite, CancellationToken::new()),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, LanceError::NonFiniteVector { index: 0 }));

    let mut wrong_dimension = search_request(table);
    wrong_dimension.vector = vec![1.0];
    let error = audit(
        root,
        before,
        adapter.search(wrong_dimension, CancellationToken::new()),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        LanceError::VectorDimension {
            expected: 2,
            actual: 1,
            ..
        }
    ));

    let mut zero_k = search_request(table);
    zero_k.k = 0;
    let error = audit(
        root,
        before,
        adapter.search(zero_k, CancellationToken::new()),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        LanceError::InvalidInput { parameter: "k", .. }
    ));
}

async fn assert_sql_attacks(adapter: &LanceAdapter, root: &Path, before: &Snapshot, table: &str) {
    for sql in [
        "SELECT * FROM a; SELECT * FROM a",
        "DELETE FROM a",
        "UPDATE a SET text = 'changed'",
        "CREATE EXTERNAL TABLE x STORED AS CSV LOCATION '/tmp/x.csv'",
        "COPY a TO '/tmp/items.parquet'",
        "EXPLAIN ANALYZE SELECT * FROM a",
        "SELECT * FROM read_parquet('/tmp/secrets.parquet')",
        "SELECT * FROM unregistered",
        "SELECT * INTO copied FROM a",
    ] {
        let request = SqlRequest::new(sql, vec![registration(table, "a", Some(1))]);
        audit(
            root,
            before,
            adapter.execute_sql(request, CancellationToken::new()),
        )
        .await
        .unwrap_err();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_dataset_all_read_workflows_are_read_only() {
    let Fixture {
        root,
        dataset,
        _temp,
    } = raw_fixture().await;
    let before = snapshot(&root);
    let adapter = audit(&root, &before, LanceAdapter::open(&dataset))
        .await
        .unwrap();
    assert_eq!(adapter.backend(), BackendKind::RawLance);
    // Mutations are refused for the same cause as every write kind (the
    // profile's write opt-in), with the same reason, so a UI shows one row.
    let capabilities = adapter.capabilities();
    let mutations = capabilities.get(CapabilityKind::Mutations).unwrap();
    assert_eq!(mutations.state, CapabilityState::PermissionDenied);
    let schema_evolution = capabilities.get(CapabilityKind::SchemaEvolution).unwrap();
    assert_eq!(schema_evolution.state, CapabilityState::PermissionDenied);
    assert_eq!(mutations.reason, schema_evolution.reason);
    let reason = mutations.reason.as_deref().unwrap();
    assert!(
        reason.starts_with(char::is_uppercase) && reason.ends_with('.'),
        "{reason}"
    );

    let page = audit(
        &root,
        &before,
        adapter.list_tables(TablePageRequest::default(), &CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(page.tables[0].name, "items");
    assert_eq!(page.next_cursor, None);

    let schema = audit(
        &root,
        &before,
        adapter.schema("items", Some(1), &CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_schema(&schema);

    let indices = audit(
        &root,
        &before,
        adapter.indexes("items", None, &CancellationToken::new()),
    )
    .await
    .unwrap();
    assert!(indices.indices.iter().any(|index| {
        index.name == "id_btree" && index.columns == ["id"] && index.index_type == "BTree"
    }));
    assert!(indices.indices.iter().any(|index| {
        index.name == "embedding_ivf" && index.columns == ["embedding"] && index.details.is_some()
    }));

    let versions = audit(
        &root,
        &before,
        adapter.versions("items", &CancellationToken::new()),
    )
    .await
    .unwrap();
    assert!(versions.resolved_version >= 4);
    assert!(versions.versions.iter().any(|version| version.version == 1));
    assert!(versions.versions.iter().any(|version| version.version == 2));

    let result = audit(
        &root,
        &before,
        adapter.scan(scan_request("items"), CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.provenance.tables[0].version, 1);
    assert_eq!(
        int32_values(&audited_batches(&root, &before, result.stream).await, "id"),
        vec![2, 3]
    );

    assert_exact_search(&adapter, &root, &before, "items").await;
    assert_approximate_search(&adapter, &root, &before, "items").await;
    assert_filter_semantics(&adapter, &root, &before, "items").await;

    let sql = "WITH ranked AS (SELECT a.id, a.group_id, row_number() OVER (ORDER BY a.id) AS rn FROM a AS a JOIN b AS b ON a.id = b.id) SELECT group_id, count(*) AS rows, sum(id) AS total FROM ranked GROUP BY group_id ORDER BY group_id";
    let request = SqlRequest::new(
        sql,
        vec![
            registration("items", "a", Some(1)),
            registration("items", "b", Some(1)),
        ],
    );
    let result = audit(
        &root,
        &before,
        adapter.execute_sql(request, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.provenance.operation, SqlOperation::Query);
    assert_eq!(result.provenance.run.tables.len(), 2);
    let batches = audited_batches(&root, &before, result.stream).await;
    assert_eq!(int32_values(&batches, "group_id"), vec![1, 2]);
    assert_eq!(int64_values(&batches, "rows"), vec![2, 2]);
    assert_eq!(int64_values(&batches, "total"), vec![3, 7]);

    let explain = SqlRequest::new(
        "EXPLAIN SELECT group_id, count(*) FROM a GROUP BY group_id",
        vec![registration("items", "a", Some(1))],
    );
    let result = audit(
        &root,
        &before,
        adapter.execute_sql(explain, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.provenance.operation, SqlOperation::Explain);
    assert!(total_rows(&audited_batches(&root, &before, result.stream).await) > 0);

    assert_sql_attacks(&adapter, &root, &before, "items").await;
    assert_cancellation(&adapter, &root, &before, "items").await;
    assert_invalid_search(&adapter, &root, &before, "items").await;

    let error = audit(
        &root,
        &before,
        adapter.schema("missing", None, &CancellationToken::new()),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, LanceError::UnknownTable { .. }));

    let mut current = ScanRequest::new("items");
    current.limit = 10;
    let result = audit(
        &root,
        &before,
        adapter.scan(current, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(
        total_rows(&audited_batches(&root, &before, result.stream).await),
        5
    );
    assert_eq!(snapshot(&root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_database_all_read_workflows_are_read_only() {
    let Fixture {
        root,
        dataset: _,
        _temp,
    } = embedded_fixture().await;
    let before = snapshot(&root);
    let adapter = audit(&root, &before, LanceAdapter::open(&root))
        .await
        .unwrap();
    assert_eq!(adapter.backend(), BackendKind::EmbeddedLanceDb);
    assert_eq!(
        adapter.capabilities().sdk.lancedb.as_deref(),
        Some("0.42.1")
    );

    let first = audit(
        &root,
        &before,
        adapter.list_tables(
            TablePageRequest {
                limit: 1,
                start_after: None,
            },
            &CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(first.tables[0].name, "items");
    assert_eq!(first.next_cursor.as_deref(), Some("items"));
    let second = audit(
        &root,
        &before,
        adapter.list_tables(
            TablePageRequest {
                limit: 1,
                start_after: first.next_cursor,
            },
            &CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(second.tables[0].name, "lookup");
    assert_eq!(second.next_cursor, None);

    let schema = audit(
        &root,
        &before,
        adapter.schema("items", Some(1), &CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_schema(&schema);
    let indices = audit(
        &root,
        &before,
        adapter.indexes("items", None, &CancellationToken::new()),
    )
    .await
    .unwrap();
    assert!(indices.indices.iter().any(|index| {
        index.name == "id_btree" && index.columns == ["id"] && index.index_type == "BTREE"
    }));
    assert!(indices.indices.iter().any(|index| {
        index.name == "embedding_ivf" && index.columns == ["embedding"] && index.details.is_some()
    }));
    let versions = audit(
        &root,
        &before,
        adapter.versions("items", &CancellationToken::new()),
    )
    .await
    .unwrap();
    assert!(versions.resolved_version >= 4);
    assert!(versions.versions.iter().any(|version| version.version == 1));
    assert!(versions.versions.iter().any(|version| version.version == 2));

    let result = audit(
        &root,
        &before,
        adapter.scan(scan_request("items"), CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(
        int32_values(&audited_batches(&root, &before, result.stream).await, "id"),
        vec![2, 3]
    );
    assert_exact_search(&adapter, &root, &before, "items").await;
    assert_approximate_search(&adapter, &root, &before, "items").await;
    assert_filter_semantics(&adapter, &root, &before, "items").await;

    let sql = "WITH ranked AS (SELECT i.id, i.group_id, l.label, row_number() OVER (ORDER BY i.id) AS rn FROM i AS i JOIN l AS l ON i.group_id = l.group_id) SELECT group_id, label, count(*) AS rows, sum(id) AS total FROM ranked GROUP BY group_id, label ORDER BY group_id";
    let request = SqlRequest::new(
        sql,
        vec![
            registration("items", "i", Some(1)),
            registration("lookup", "l", Some(1)),
        ],
    );
    let result = audit(
        &root,
        &before,
        adapter.execute_sql(request, CancellationToken::new()),
    )
    .await
    .unwrap();
    let batches = audited_batches(&root, &before, result.stream).await;
    assert_eq!(int32_values(&batches, "group_id"), vec![1, 2]);
    assert_eq!(string_values(&batches, "label"), vec!["core", "其他"]);
    assert_eq!(int64_values(&batches, "rows"), vec![2, 2]);
    assert_eq!(int64_values(&batches, "total"), vec![3, 7]);

    let explain = SqlRequest::new(
        "EXPLAIN SELECT id FROM i WHERE id = 1",
        vec![registration("items", "i", Some(1))],
    );
    let result = audit(
        &root,
        &before,
        adapter.execute_sql(explain, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.provenance.operation, SqlOperation::Explain);
    assert!(total_rows(&audited_batches(&root, &before, result.stream).await) > 0);

    assert_sql_attacks(&adapter, &root, &before, "items").await;
    assert_cancellation(&adapter, &root, &before, "items").await;
    assert_invalid_search(&adapter, &root, &before, "items").await;

    let error = audit(
        &root,
        &before,
        adapter.schema("missing", None, &CancellationToken::new()),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, LanceError::UnknownTable { .. }));
    let mut current = ScanRequest::new("items");
    current.limit = 10;
    let result = audit(
        &root,
        &before,
        adapter.scan(current, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(
        total_rows(&audited_batches(&root, &before, result.stream).await),
        5
    );
    assert_eq!(snapshot(&root), before);
}

#[tokio::test]
async fn invalid_opens_never_create_or_modify_paths() {
    let temp = tempfile::tempdir().unwrap();
    let missing_dataset = temp.path().join("missing.lance");
    assert!(LanceAdapter::open_raw(&missing_dataset).await.is_err());
    assert!(!missing_dataset.exists());

    let missing_database = temp.path().join("missing-db");
    assert!(
        LanceAdapter::open_embedded(&missing_database)
            .await
            .is_err()
    );
    assert!(!missing_database.exists());

    let empty = temp.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let before = snapshot(&empty);
    assert!(LanceAdapter::open(&empty).await.is_err());
    assert_eq!(snapshot(&empty), before);

    let fake = temp.path().join("fake.lance");
    std::fs::create_dir(&fake).unwrap();
    let before = snapshot(&fake);
    assert!(LanceAdapter::open_raw(&fake).await.is_err());
    assert_eq!(snapshot(&fake), before);

    let file = temp.path().join("not-a-directory");
    std::fs::write(&file, b"unchanged").unwrap();
    assert!(LanceAdapter::open_raw(&file).await.is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"unchanged");
}
