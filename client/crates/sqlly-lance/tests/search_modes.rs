use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use arrow_array::{
    Array, FixedSizeListArray, Float32Array, Float64Array, Int32Array, RecordBatch,
    RecordBatchIterator, RecordBatchReader, StringArray, UInt32Array,
};
use arrow_schema::{DataType, Field, Schema};
use futures::{StreamExt, TryStreamExt};
use lancedb::index::{Index, vector::IvfFlatIndexBuilder};
use sqlly_lance::search_modes::*;
use sqlly_lance::*;
use tempfile::TempDir;

#[derive(Clone, Copy, Debug)]
enum FixtureKind {
    Raw,
    Embedded,
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    dataset: PathBuf,
    kind: FixtureKind,
}

impl Fixture {
    async fn new(kind: FixtureKind) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let connection = lancedb::connect(root.to_str().unwrap())
            .execute()
            .await
            .unwrap();
        connection
            .create_table("items", reader(batch()))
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
        table
            .create_index(&["text"], Index::FTS(Default::default()))
            .name("text_fts".to_owned())
            .execute()
            .await
            .unwrap();
        drop(table);
        drop(connection);
        let dataset = root.join("items.lance");
        Self {
            _temp: temp,
            root,
            dataset,
            kind,
        }
    }

    async fn adapter(&self) -> LanceAdapter {
        match self.kind {
            FixtureKind::Raw => LanceAdapter::open_raw(&self.dataset).await.unwrap(),
            FixtureKind::Embedded => LanceAdapter::open_embedded(&self.root).await.unwrap(),
        }
    }
}

fn batch() -> RecordBatch {
    let ids = Int32Array::from(vec![1, 2, 3, 4, 5, 6]);
    let groups = Int32Array::from(vec![1, 1, 1, 2, 1, 1]);
    let texts = StringArray::from(vec![
        "needle needle needle needle",
        "needle needle",
        "vector only",
        "needle needle needle needle needle",
        "other",
        "needle",
    ]);
    let vectors = [
        [0.0, 0.0],
        [9.0, 0.0],
        [0.1, 0.0],
        [0.05, 0.0],
        [0.2, 0.0],
        [8.0, 0.0],
    ];
    let vector_values = Arc::new(Float32Array::from_iter_values(
        vectors.iter().flat_map(|vector| vector.iter().copied()),
    ));
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let vector_array = Arc::new(
        FixedSizeListArray::try_new(vector_element.clone(), 2, vector_values, None).unwrap(),
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("group_id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, false),
        Field::new(
            "embedding",
            DataType::FixedSizeList(vector_element, 2),
            false,
        ),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(ids),
            Arc::new(groups),
            Arc::new(texts),
            vector_array,
        ],
    )
    .unwrap()
}

fn reader(batch: RecordBatch) -> Box<dyn RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

fn vector_request() -> SearchRequest {
    let mut request = SearchRequest::new("items", "embedding", vec![0.0, 0.0]);
    request.k = 3;
    request.projection = vec!["id".to_owned(), "text".to_owned()];
    request.filter = Some("group_id = 1".to_owned());
    request
}

fn full_text_request() -> FullTextSearchRequest {
    let mut request = FullTextSearchRequest::new("items", "text", "needle");
    request.k = 3;
    request.projection = vec!["id".to_owned(), "text".to_owned()];
    request.filter = Some("group_id = 1".to_owned());
    request
}

fn hybrid_request() -> HybridSearchRequest {
    let mut request = HybridSearchRequest::new(vector_request(), "text", "needle");
    request.vector.mode = SearchMode::Approximate;
    request.vector.nprobes = Some(1);
    request.vector.refine_factor = Some(2);
    request
}

fn int32_values(batches: &[RecordBatch], name: &str) -> Vec<i32> {
    batches
        .iter()
        .flat_map(|batch| {
            let values = batch
                .column_by_name(name)
                .unwrap()
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| values.value(row))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn string_values(batches: &[RecordBatch], name: &str) -> Vec<String> {
    batches
        .iter()
        .flat_map(|batch| {
            let values = batch
                .column_by_name(name)
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| values.value(row).to_owned())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn float32_values(batches: &[RecordBatch], name: &str) -> Vec<Option<f32>> {
    batches
        .iter()
        .flat_map(|batch| {
            let values = batch
                .column_by_name(name)
                .unwrap()
                .as_any()
                .downcast_ref::<Float32Array>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| (!values.is_null(row)).then(|| values.value(row)))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn float64_values(batches: &[RecordBatch], name: &str) -> Vec<f64> {
    batches
        .iter()
        .flat_map(|batch| {
            let values = batch
                .column_by_name(name)
                .unwrap()
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| values.value(row))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn uint32_values(batches: &[RecordBatch], name: &str) -> Vec<Option<u32>> {
    batches
        .iter()
        .flat_map(|batch| {
            let values = batch
                .column_by_name(name)
                .unwrap()
                .as_any()
                .downcast_ref::<UInt32Array>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| (!values.is_null(row)).then(|| values.value(row)))
                .collect::<Vec<_>>()
        })
        .collect()
}

async fn exercise_backend(kind: FixtureKind) {
    let fixture = Fixture::new(kind).await;
    let before = snapshot(&fixture.root);
    let adapter = fixture.adapter().await;
    assert_eq!(
        adapter
            .capabilities()
            .get(CapabilityKind::FullTextSearch)
            .unwrap()
            .state,
        CapabilityState::Supported
    );
    assert_eq!(
        adapter
            .capabilities()
            .get(CapabilityKind::HybridSearch)
            .unwrap()
            .state,
        CapabilityState::Supported
    );
    let current_version = adapter
        .schema("items", None, &CancellationToken::new())
        .await
        .unwrap()
        .resolved_version;
    assert!(current_version > 1);

    let vector = adapter
        .search(vector_request(), CancellationToken::new())
        .await
        .unwrap();
    let vector_batches = vector.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(int32_values(&vector_batches, "id"), vec![1, 3, 5]);

    let full_text = adapter
        .search_full_text(full_text_request(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(full_text.provenance.run.tables[0].version, current_version);
    assert_eq!(full_text.provenance.execution, SearchExecution::FullText);
    assert_eq!(full_text.provenance.score.kind, ScoreKind::NativeBm25);
    assert_eq!(full_text.provenance.score.column, "_score");
    assert!(!full_text.provenance.score.smaller_is_better);
    assert_eq!(full_text.provenance.filter, FilterSemantics::Prefilter);
    assert_eq!(full_text.provenance.index.name, "text_fts");
    assert_eq!(full_text.provenance.index.column, "text");
    assert!(full_text.provenance.execution_plan.is_some());
    let full_text_batches = full_text.stream.try_collect::<Vec<_>>().await.unwrap();
    let full_text_ids = int32_values(&full_text_batches, "id");
    assert_eq!(full_text_ids.len(), 3);
    assert_eq!(full_text_ids[0], 1);
    assert!(full_text_ids.contains(&2));
    assert!(full_text_ids.contains(&6));
    assert!(!full_text_ids.contains(&3));
    assert_eq!(string_values(&full_text_batches, "text").len(), 3);
    assert!(
        full_text_batches[0]
            .schema()
            .field_with_name("group_id")
            .is_err()
    );
    assert!(
        full_text_batches[0]
            .schema()
            .field_with_name("embedding")
            .is_err()
    );
    assert!(
        float32_values(&full_text_batches, "_score")
            .into_iter()
            .flatten()
            .all(|score| score.is_finite())
    );

    let mut prefilter = full_text_request();
    prefilter.k = 1;
    let prefiltered = adapter
        .search_full_text(prefilter.clone(), CancellationToken::new())
        .await
        .unwrap();
    let prefiltered = prefiltered.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(int32_values(&prefiltered, "id"), vec![1]);
    prefilter.prefilter = false;
    let postfiltered = adapter
        .search_full_text(prefilter, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(postfiltered.provenance.filter, FilterSemantics::Postfilter);
    let postfiltered = postfiltered.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(int32_values(&postfiltered, "id"), Vec::<i32>::new());

    let mut invalid_filter = full_text_request();
    invalid_filter.filter = Some("missing_filter_column = 1".to_owned());
    let error = adapter
        .search_full_text(invalid_filter, CancellationToken::new())
        .await
        .unwrap_err();
    match (fixture.kind, error) {
        (
            FixtureKind::Raw,
            LanceError::Lance {
                source: lance::Error::InvalidInput { .. },
                ..
            },
        ) => {}
        (
            FixtureKind::Embedded,
            LanceError::LanceDb {
                source: lancedb::Error::FieldNotFound { name, .. },
                ..
            },
        ) if name == "missing_filter_column" => {}
        (kind, error) => panic!("unexpected engine error for {kind:?}: {error:?}"),
    }

    let mut pre_index = full_text_request();
    pre_index.version = Some(1);
    let error = adapter
        .search_full_text(pre_index, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LanceError::MissingFullTextIndex {
            table,
            column,
            version: 1,
        } if table == "items" && column == "text"
    ));

    let mut tuned = vector_request();
    tuned.mode = SearchMode::Approximate;
    tuned.nprobes = Some(1);
    tuned.refine_factor = Some(2);
    let tuned_result = adapter
        .search(tuned.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(tuned_result.provenance.execution, SearchExecution::Ann);
    let plan = tuned_result.provenance.execution_plan.as_deref().unwrap();
    assert!(
        plan.contains("probes") || plan.contains("nprobes"),
        "{plan}"
    );
    assert!(plan.contains("refine") || plan.contains("Refine"), "{plan}");
    let tuned_batches = tuned_result.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(int32_values(&tuned_batches, "id"), vec![1, 3, 5]);

    let mut zero_nprobes = tuned.clone();
    zero_nprobes.nprobes = Some(0);
    let error = adapter
        .search(zero_nprobes, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LanceError::InvalidInput {
            parameter: "nprobes",
            ..
        }
    ));
    let mut zero_refine = tuned.clone();
    zero_refine.refine_factor = Some(0);
    let error = adapter
        .search(zero_refine, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LanceError::InvalidInput {
            parameter: "refine_factor",
            ..
        }
    ));
    let mut exact_nprobes = vector_request();
    exact_nprobes.nprobes = Some(1);
    let error = adapter
        .search(exact_nprobes, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LanceError::InvalidInput {
            parameter: "nprobes",
            ..
        }
    ));
    let mut exact_refine = vector_request();
    exact_refine.refine_factor = Some(2);
    let error = adapter
        .search(exact_refine, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LanceError::InvalidInput {
            parameter: "refine_factor",
            ..
        }
    ));

    let first = adapter
        .search_hybrid(hybrid_request(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(first.provenance.execution, SearchExecution::HybridRrf);
    assert_eq!(first.provenance.vector_execution, SearchExecution::Ann);
    assert_eq!(first.provenance.score.kind, ScoreKind::DerivedRrf);
    assert_eq!(first.provenance.score.column, RRF_SCORE_COLUMN);
    assert!(!first.provenance.score.smaller_is_better);
    assert_eq!(
        first.provenance.fusion.measurement,
        FusionMeasurement::IndependentlyMeasured
    );
    assert_eq!(first.provenance.fusion.rank_constant, 60);
    assert!(first.provenance.component_plans.vector.is_some());
    assert!(first.provenance.component_plans.full_text.is_some());
    assert_eq!(first.provenance.run.tables[0].version, current_version);
    let first_batches = first.stream.try_collect::<Vec<_>>().await.unwrap();
    let second = adapter
        .search_hybrid(hybrid_request(), CancellationToken::new())
        .await
        .unwrap();
    let second_batches = second.stream.try_collect::<Vec<_>>().await.unwrap();
    let first_ids = int32_values(&first_batches, "id");
    assert_eq!(first_ids, vec![1, 2, 3]);
    assert_eq!(int32_values(&second_batches, "id"), first_ids);
    assert_eq!(
        float64_values(&first_batches, RRF_SCORE_COLUMN),
        float64_values(&second_batches, RRF_SCORE_COLUMN)
    );
    assert_eq!(
        uint32_values(&first_batches, VECTOR_RANK_COLUMN)[0],
        Some(1)
    );
    assert_eq!(uint32_values(&first_batches, FTS_RANK_COLUMN)[0], Some(1));
    assert_eq!(uint32_values(&first_batches, VECTOR_RANK_COLUMN)[1], None);
    assert_eq!(uint32_values(&first_batches, FTS_RANK_COLUMN)[1], Some(2));
    assert_eq!(
        uint32_values(&first_batches, VECTOR_RANK_COLUMN)[2],
        Some(2)
    );
    assert_eq!(uint32_values(&first_batches, FTS_RANK_COLUMN)[2], None);
    let vector_ranks = uint32_values(&first_batches, VECTOR_RANK_COLUMN);
    let fts_ranks = uint32_values(&first_batches, FTS_RANK_COLUMN);
    for (index, relevance) in float64_values(&first_batches, RRF_SCORE_COLUMN)
        .into_iter()
        .enumerate()
    {
        let expected = vector_ranks[index]
            .map(|rank| 1.0 / (60.0 + f64::from(rank)))
            .unwrap_or(0.0)
            + fts_ranks[index]
                .map(|rank| 1.0 / (60.0 + f64::from(rank)))
                .unwrap_or(0.0);
        assert!((relevance - expected).abs() < 1e-12);
    }
    assert!(float32_values(&first_batches, VECTOR_SCORE_COLUMN)[0].is_some());
    assert!(float32_values(&first_batches, FTS_SCORE_COLUMN)[0].is_some());
    assert!(
        first_batches[0]
            .schema()
            .field_with_name("group_id")
            .is_err()
    );
    assert!(
        first_batches[0]
            .schema()
            .field_with_name("embedding")
            .is_err()
    );

    let mut invalid_rrf = hybrid_request();
    invalid_rrf.rrf.rank_constant = 0;
    let error = adapter
        .search_hybrid(invalid_rrf, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LanceError::InvalidInput {
            parameter: "rrf.rank_constant",
            ..
        }
    ));

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = adapter
        .search_full_text(full_text_request(), cancelled.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::Cancelled));
    let error = adapter
        .search_hybrid(hybrid_request(), cancelled)
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::Cancelled));

    let stream_cancellation = CancellationToken::new();
    let streaming = adapter
        .search_full_text(full_text_request(), stream_cancellation.clone())
        .await
        .unwrap();
    stream_cancellation.cancel();
    let mut stream = streaming.stream;
    assert!(matches!(
        stream.next().await.unwrap().unwrap_err(),
        LanceError::Cancelled
    ));
    assert!(stream.next().await.is_none());
    assert_eq!(snapshot(&fixture.root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_native_search_modes_and_ann_tuning_are_read_only() {
    exercise_backend(FixtureKind::Raw).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_native_search_modes_and_ann_tuning_are_read_only() {
    exercise_backend(FixtureKind::Embedded).await;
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

/// A filter is about the rows of the table that is searched. It can't read
/// another one, which the table lists of an agent rely on.
#[tokio::test]
async fn a_filter_reads_no_other_table() {
    let fixture = Fixture::new(FixtureKind::Embedded).await;
    let connection = lancedb::connect(fixture.root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    connection
        .create_table("other", reader(batch()))
        .execute()
        .await
        .unwrap();
    let adapter = fixture.adapter().await;
    for filter in [
        "id IN (SELECT id FROM other)",
        "id = (SELECT max(id) FROM other)",
        "EXISTS (SELECT 1 FROM other)",
        "id = ANY (SELECT id FROM other)",
        "id > 0 UNION SELECT 1 FROM other",
        "other.id = 1",
    ] {
        for prefilter in [true, false] {
            let mut request = full_text_request();
            request.filter = Some(filter.to_owned());
            request.prefilter = prefilter;
            let read = match adapter
                .search_full_text(request, CancellationToken::new())
                .await
            {
                Ok(run) => run.stream.try_collect::<Vec<_>>().await.map(|_| ()).is_ok(),
                Err(_) => false,
            };
            assert!(!read, "{filter}");
        }
    }
    // Lance reads one statement and leaves the rest of the text alone.
    let mut found = Vec::new();
    for filter in ["id < 3", "id < 3; SELECT id FROM other"] {
        let mut request = full_text_request();
        request.filter = Some(filter.to_owned());
        let run = adapter
            .search_full_text(request, CancellationToken::new())
            .await
            .unwrap();
        let rows = run.stream.try_collect::<Vec<_>>().await.unwrap();
        found.push(int32_values(&rows, "id"));
    }
    assert!(!found[0].is_empty());
    assert_eq!(found[0], found[1]);
}
