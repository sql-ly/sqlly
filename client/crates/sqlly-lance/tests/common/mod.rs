use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use arrow_array::types::Int32Type;
use arrow_array::{
    BinaryArray, FixedSizeListArray, Float32Array, Int32Array, ListArray, RecordBatch,
    RecordBatchIterator, StringArray, StructArray,
};
use arrow_schema::{DataType, Field, Fields, Schema};
use lance::Dataset;
use lancedb::Connection;
use lancedb::index::{Index, vector::IvfFlatIndexBuilder};
use tempfile::TempDir;

#[derive(Clone)]
struct Row {
    id: i32,
    group_id: i32,
    text: Option<&'static str>,
    payload: Option<&'static [u8]>,
    flags: Option<&'static [i32]>,
    vector: [f32; 2],
}

impl Row {
    fn new(id: i32, text: Option<&'static str>, vector: [f32; 2]) -> Self {
        Self {
            id,
            group_id: if id <= 2 { 1 } else { 2 },
            text,
            payload: match id {
                1 => Some(&[0, 1, 2, 255]),
                3 => Some(&[9, 8, 7]),
                _ => None,
            },
            flags: match id {
                1 => Some(&[1, 2]),
                2 => None,
                3 => Some(&[]),
                4 => Some(&[4]),
                _ => Some(&[5, 6]),
            },
            vector,
        }
    }
}

fn initial_rows() -> Vec<Row> {
    vec![
        Row::new(1, Some("hello 世界"), [0.0, 0.0]),
        Row::new(2, None, [1.0, 0.0]),
        Row::new(3, Some("Ελληνικά"), [0.0, 2.0]),
        Row::new(4, Some("東京"), [3.0, 0.0]),
    ]
}

fn appended_rows() -> Vec<Row> {
    vec![Row::new(5, Some("追加 🚀"), [0.8, 0.0])]
}

fn batch(rows: &[Row]) -> RecordBatch {
    let ids = Arc::new(Int32Array::from_iter_values(rows.iter().map(|row| row.id)));
    let group_ids = Arc::new(Int32Array::from_iter_values(
        rows.iter().map(|row| row.group_id),
    ));
    let texts = Arc::new(StringArray::from(
        rows.iter().map(|row| row.text).collect::<Vec<_>>(),
    ));
    let payloads = Arc::new(BinaryArray::from(
        rows.iter().map(|row| row.payload).collect::<Vec<_>>(),
    ));
    let categories = Arc::new(StringArray::from(
        rows.iter()
            .map(|row| Some(if row.group_id == 1 { "core" } else { "other" }))
            .collect::<Vec<_>>(),
    ));
    let flag_values = rows
        .iter()
        .map(|row| {
            row.flags
                .map(|flags| flags.iter().copied().map(Some).collect::<Vec<_>>())
        })
        .collect::<Vec<_>>();
    let flags = Arc::new(ListArray::from_iter_primitive::<Int32Type, _, _>(
        flag_values,
    ));
    let struct_fields = Fields::from(vec![
        Field::new("category", DataType::Utf8, true),
        Field::new(
            "flags",
            DataType::List(Arc::new(Field::new("item", DataType::Int32, true))),
            true,
        ),
    ]);
    let attributes = Arc::new(StructArray::new(
        struct_fields.clone(),
        vec![categories, flags],
        None,
    ));
    let vector_values = Arc::new(Float32Array::from_iter_values(
        rows.iter().flat_map(|row| row.vector),
    ));
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let vectors = Arc::new(
        FixedSizeListArray::try_new(vector_element.clone(), 2, vector_values, None).unwrap(),
    );

    let schema = Arc::new(
        Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("group_id", DataType::Int32, false),
            Field::new("text", DataType::Utf8, true),
            Field::new("payload", DataType::Binary, true),
            Field::new("attributes", DataType::Struct(struct_fields), true),
            Field::new(
                "embedding",
                DataType::FixedSizeList(vector_element, 2),
                true,
            )
            .with_metadata(HashMap::from([(
                "embedding.model".to_owned(),
                "synthetic-test-v1".to_owned(),
            )])),
        ])
        .with_metadata(HashMap::from([(
            "fixture".to_owned(),
            "sqlly-lance-integration".to_owned(),
        )])),
    );
    RecordBatch::try_new(
        schema,
        vec![ids, group_ids, texts, payloads, attributes, vectors],
    )
    .unwrap()
}

fn reader(batch: RecordBatch) -> Box<dyn arrow_array::RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

pub struct Fixture {
    pub _temp: TempDir,
    pub root: PathBuf,
    pub dataset: PathBuf,
}

pub async fn raw_fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let table = connection
        .create_table("items", reader(batch(&initial_rows())))
        .execute()
        .await
        .unwrap();
    drop(table);

    let dataset_path = root.join("items.lance");
    let mut dataset = Dataset::open(dataset_path.to_str().unwrap()).await.unwrap();
    dataset
        .append(reader(batch(&appended_rows())), None)
        .await
        .unwrap();
    drop(dataset);

    create_indexes(&connection).await;
    Fixture {
        _temp: temp,
        root,
        dataset: dataset_path,
    }
}

pub async fn embedded_fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let table = connection
        .create_table("items", reader(batch(&initial_rows())))
        .execute()
        .await
        .unwrap();
    table
        .add(reader(batch(&appended_rows())))
        .execute()
        .await
        .unwrap();
    create_indexes(&connection).await;
    create_lookup(&connection).await;
    Fixture {
        dataset: root.join("items.lance"),
        _temp: temp,
        root,
    }
}

async fn create_indexes(connection: &Connection) {
    let table = connection.open_table("items").execute().await.unwrap();
    table
        .create_index(&["id"], Index::BTree(Default::default()))
        .name("id_btree".to_owned())
        .execute()
        .await
        .unwrap();
    let table = connection.open_table("items").execute().await.unwrap();
    table
        .create_index(
            &["embedding"],
            Index::IvfFlat(IvfFlatIndexBuilder::default().num_partitions(1)),
        )
        .name("embedding_ivf".to_owned())
        .execute()
        .await
        .unwrap();
}

async fn create_lookup(connection: &Connection) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("group_id", DataType::Int32, false),
        Field::new("label", DataType::Utf8, false),
    ]));
    let lookup = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec!["core", "其他"])),
        ],
    )
    .unwrap();
    connection
        .create_table("lookup", reader(lookup))
        .execute()
        .await
        .unwrap();
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    kind: &'static str,
    len: u64,
    modified: SystemTime,
    content_hash: u64,
}

pub type Snapshot = BTreeMap<PathBuf, Fingerprint>;

pub fn snapshot(root: &Path) -> Snapshot {
    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    files
}

fn collect(root: &Path, directory: &Path, files: &mut Snapshot) {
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
            collect(root, &path, files);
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

#[allow(dead_code)]
pub async fn audit<F, T>(root: &Path, before: &Snapshot, operation: F) -> T
where
    F: Future<Output = T>,
{
    let result = operation.await;
    assert_eq!(&snapshot(root), before, "read operation modified {root:?}");
    result
}
