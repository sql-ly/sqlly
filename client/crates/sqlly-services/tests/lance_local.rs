#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use arrow_array::{
    FixedSizeListArray, Float32Array, Int32Array, RecordBatch, RecordBatchIterator,
    RecordBatchReader, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use lancedb::index::Index;
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ObjectKind};
use sqlly_services::{
    ConnectionManager, DefaultConnectionManager, DefaultMetadataService, DefaultQueryExecutor,
    MetadataService, QueryEvent, QueryExecutor, QueryHandle,
};
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    profile: ConnectionProfile,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_lance_services_end_to_end() {
    exercise_services(DatabaseType::Lance).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_lancedb_services_end_to_end() {
    exercise_services(DatabaseType::LanceDb).await;
}

async fn exercise_services(database_type: DatabaseType) {
    let fixture = create_fixture(database_type).await;
    let before = snapshot(&fixture.root);
    assert!(
        before
            .keys()
            .any(|path| path.starts_with(Path::new("items.lance"))),
        "fixture snapshot must contain the Lance dataset"
    );

    let connections = DefaultConnectionManager::new();
    audit(
        &fixture.root,
        &before,
        connections.test_connection(&fixture.profile),
    )
    .await
    .unwrap();
    let databases = audit(
        &fixture.root,
        &before,
        connections.list_databases(&fixture.profile),
    )
    .await
    .unwrap();
    assert_eq!(databases.len(), 1);
    assert_eq!(databases[0].name, "main");
    assert_eq!(databases[0].state, "ONLINE");
    assert_eq!(databases[0].compatibility_level, None);

    let queries = Arc::new(DefaultQueryExecutor::new());
    let metadata = DefaultMetadataService::new(queries.clone());

    let tables = audit(
        &fixture.root,
        &before,
        metadata.list_tables(&fixture.profile, "main", Some("main")),
    )
    .await
    .unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].name, "items");
    assert_eq!(tables[0].schema.as_deref(), Some("main"));
    assert_eq!(tables[0].kind, ObjectKind::Table);

    let columns = audit(
        &fixture.root,
        &before,
        metadata.list_columns(&fixture.profile, "main", "main", "items"),
    )
    .await
    .unwrap();
    assert_eq!(
        columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "name", "embedding"]
    );
    assert!(
        columns
            .iter()
            .all(|column| column.kind == ObjectKind::Column)
    );
    assert_eq!(columns[0].detail.as_deref(), Some("Int32, not null"));
    assert_eq!(columns[1].detail.as_deref(), Some("Utf8, nullable"));
    assert!(
        columns[2]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("FixedSizeList") && detail.ends_with("not null"))
    );

    let indexes = audit(
        &fixture.root,
        &before,
        metadata.list_indexes(&fixture.profile, "main", "main", "items"),
    )
    .await
    .unwrap();
    let index = indexes
        .iter()
        .find(|index| index.name == "id_btree")
        .unwrap_or_else(|| panic!("missing real B-tree index: {indexes:?}"));
    assert_eq!(index.kind, ObjectKind::Index);
    assert!(
        index
            .detail
            .as_deref()
            .is_some_and(|detail| detail.eq_ignore_ascii_case("btree")),
        "unexpected index detail: {index:?}"
    );

    let versions = audit(
        &fixture.root,
        &before,
        metadata.list_dataset_versions(&fixture.profile, "main", "main", "items"),
    )
    .await
    .unwrap();
    assert!(versions.len() >= 2, "missing dataset history: {versions:?}");
    assert!(versions.iter().any(|version| version.version == 1));
    assert!(versions.iter().any(|version| version.version == 2));
    let current = versions
        .iter()
        .filter(|version| version.is_current)
        .collect::<Vec<_>>();
    assert_eq!(
        current.len(),
        1,
        "expected one current version: {versions:?}"
    );
    let latest = versions
        .iter()
        .map(|version| version.version)
        .max()
        .unwrap();
    assert_eq!(current[0].version, latest);
    assert!(
        latest >= 3,
        "index creation should have a version: {versions:?}"
    );

    let events = audit(
        &fixture.root,
        &before,
        execute_query(
            queries.as_ref(),
            &fixture.profile,
            "SELECT id, name FROM items WHERE id >= 2 ORDER BY id",
        ),
    )
    .await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, QueryEvent::Started))
            .count(),
        1,
        "unexpected event stream: {events:?}"
    );
    let result_columns = events
        .iter()
        .find_map(|event| match event {
            QueryEvent::ResultSet { index: 0, columns } => Some(columns),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing result schema: {events:?}"));
    assert_eq!(result_columns.len(), 2);
    assert_eq!(result_columns[0].name, "id");
    assert_eq!(result_columns[0].data_type, "Int32");
    assert!(!result_columns[0].nullable);
    assert_eq!(result_columns[1].name, "name");
    assert_eq!(result_columns[1].data_type, "Utf8");
    assert!(result_columns[1].nullable);
    let rows = events
        .iter()
        .flat_map(|event| match event {
            QueryEvent::Rows { index: 0, rows } => rows.clone(),
            _ => Vec::new(),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        vec![
            vec![CellValue::I64(2), CellValue::Null],
            vec![CellValue::I64(3), CellValue::String("gamma".to_owned())],
        ]
    );
    assert!(
        matches!(events.last(), Some(QueryEvent::Completed { .. })),
        "query did not complete normally: {events:?}"
    );

    let rejected = audit(
        &fixture.root,
        &before,
        execute_query(
            queries.as_ref(),
            &fixture.profile,
            "SELECT * FROM unregistered",
        ),
    )
    .await;
    match rejected.last() {
        Some(QueryEvent::Error { message }) => assert!(
            message.to_ascii_lowercase().contains("unregistered"),
            "rejection should name the unregistered relation: {message}"
        ),
        _ => panic!("unregistered relation was not rejected: {rejected:?}"),
    }

    let cancelled = audit(&fixture.root, &before, async {
        let mut handle = queries
            .execute(
                &fixture.profile,
                "SELECT a.id FROM items AS a CROSS JOIN items AS b CROSS JOIN items AS c CROSS JOIN items AS d CROSS JOIN items AS e CROSS JOIN items AS f",
                1,
            )
            .await
            .unwrap();
        queries.cancel(&handle.task_id).await.unwrap();
        collect_events(&mut handle).await
    })
    .await;
    assert!(
        matches!(cancelled.last(), Some(QueryEvent::Cancelled)),
        "bounded query stream was not cancelled: {cancelled:?}"
    );

    assert_eq!(snapshot(&fixture.root), before);
}

async fn create_fixture(database_type: DatabaseType) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let table = connection
        .create_table(
            "items",
            reader(batch(&[
                (1, Some("alpha"), [0.0, 0.0]),
                (2, None, [1.0, 0.0]),
            ])),
        )
        .execute()
        .await
        .unwrap();
    table
        .add(reader(batch(&[(3, Some("gamma"), [0.0, 2.0])])))
        .execute()
        .await
        .unwrap();
    let table = connection.open_table("items").execute().await.unwrap();
    table
        .create_index(&["id"], Index::BTree(Default::default()))
        .name("id_btree".to_owned())
        .execute()
        .await
        .unwrap();
    drop(table);
    drop(connection);

    let profile_path = if database_type == DatabaseType::Lance {
        root.join("items.lance")
    } else {
        root.clone()
    };
    let profile = ConnectionProfile::lance_local("smoke", &profile_path, database_type).unwrap();
    Fixture {
        _temp: temp,
        root,
        profile,
    }
}

fn batch(rows: &[(i32, Option<&str>, [f32; 2])]) -> RecordBatch {
    let ids = Arc::new(Int32Array::from_iter_values(rows.iter().map(|row| row.0)));
    let names = Arc::new(StringArray::from(
        rows.iter().map(|row| row.1).collect::<Vec<_>>(),
    ));
    let vector_values = Arc::new(Float32Array::from_iter_values(
        rows.iter().flat_map(|row| row.2),
    ));
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let vectors = Arc::new(
        FixedSizeListArray::try_new(vector_element.clone(), 2, vector_values, None).unwrap(),
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("name", DataType::Utf8, true),
        Field::new(
            "embedding",
            DataType::FixedSizeList(vector_element, 2),
            false,
        ),
    ]));
    RecordBatch::try_new(schema, vec![ids, names, vectors]).unwrap()
}

fn reader(batch: RecordBatch) -> Box<dyn RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

async fn execute_query(
    queries: &DefaultQueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
) -> Vec<QueryEvent> {
    let mut handle = queries.execute(profile, sql, 16).await.unwrap();
    collect_events(&mut handle).await
}

async fn collect_events(handle: &mut QueryHandle) -> Vec<QueryEvent> {
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = handle.events.recv().await {
            events.push(event);
        }
    })
    .await
    .expect("query event stream timed out");
    events
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    kind: &'static str,
    len: u64,
    modified: SystemTime,
    content_hash: u64,
}

type Snapshot = BTreeMap<PathBuf, Fingerprint>;

fn snapshot(root: &Path) -> Snapshot {
    let mut files = BTreeMap::new();
    collect_files(root, root, &mut files);
    files
}

fn collect_files(root: &Path, directory: &Path, files: &mut Snapshot) {
    let mut entries = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    entries.sort();
    for path in entries {
        let metadata = fs::symlink_metadata(&path).unwrap();
        let relative = path.strip_prefix(root).unwrap().to_path_buf();
        if metadata.is_dir() {
            files.insert(
                relative,
                Fingerprint {
                    kind: "directory",
                    len: 0,
                    modified: metadata.modified().unwrap(),
                    content_hash: 0,
                },
            );
            collect_files(root, &path, files);
        } else {
            let contents = fs::read(&path).unwrap();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            contents.hash(&mut hasher);
            files.insert(
                relative,
                Fingerprint {
                    kind: "file",
                    len: contents.len() as u64,
                    modified: metadata.modified().unwrap(),
                    content_hash: hasher.finish(),
                },
            );
        }
    }
}

async fn audit<F, T>(root: &Path, before: &Snapshot, operation: F) -> T
where
    F: Future<Output = T>,
{
    let result = operation.await;
    assert_eq!(&snapshot(root), before, "read operation modified {root:?}");
    result
}
