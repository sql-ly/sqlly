#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{
    FixedSizeListArray, Float32Array, Int32Array, RecordBatch, RecordBatchIterator, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use lancedb::Connection;
use lancedb::index::Index;
use lancedb::index::vector::IvfPqIndexBuilder;
use serde::Serialize;
use sqlly_lance::{DistanceMetric, LanceAdapter, SearchMode, SearchRequest};

const GENERATOR_ID: &str = "generate-studio-demo";
const DIMENSIONS: i32 = 8;
const DEFAULT_ROWS: usize = 5_120;
const MODEL_ID: &str = "synthetic-handcrafted-v1";
const QUERY_COUNT: usize = 60;
/// Search Lab's suite query for the search last run on the Search tab.
const SEARCH_LAB_QUERY_ID: &str = "lance.current_search";
const SEARCH_LAB_JUDGMENT_FILE: &str = "search-lab-judgments.jsonl";
/// Search Lab judgments for the judged query approximate search does worst
/// on, so the exact and approximate lanes score differently.
const SEARCH_LAB_APPROXIMATE_MISS_FILE: &str = "search-lab-judgments-approximate-miss.jsonl";
/// The synthetic RAG traces, copied beside the demo with their dataset
/// versions set to the releases generated here.
const RAG_TRACE_DIR: &str = "traces";
const RAG_TRACE_FILE: &str = "context-budget-drop.jsonl";
const RAG_TRACE_FIXTURE: &str =
    include_str!("../../../fixtures/lance-studio/traces/context-budget-drop.jsonl");
/// The fixture trace whose retrieval came back empty: it ran on the bad
/// release; every other trace ran on the good one.
const BAD_RELEASE_TRACE_ID: &str = "acme-e417-empty-retrieval";
const FULL_TEXT_COLUMN: &str = "text";
const VECTOR_INDEX_NAME: &str = "vector_ivf_pq";
/// 5,120 rows in 16 partitions is 320 rows each, enough to train IVF.
const VECTOR_INDEX_PARTITIONS: u32 = 16;
/// One 8-dimension sub-vector (256 codes for 5,120 rows): many chunks share
/// a code, so approximate search visibly loses recall against exact search
/// (about half the judged queries keep their chunk first). Two sub-vectors
/// kept every judged query first, which hides the lane's trade-off.
const VECTOR_INDEX_SUB_VECTORS: u32 = 1;
const GOOD_TAG: &str = "good-release";
const BAD_TAG: &str = "bad-release";

#[derive(Clone)]
struct Chunk {
    id: String,
    document_id: String,
    section: String,
    text: Option<String>,
    region: String,
    product: String,
    revision: i32,
    vector: [f32; DIMENSIONS as usize],
    source_offset: i32,
}

#[derive(Serialize)]
struct Manifest {
    schema_version: u32,
    generator: &'static str,
    synthetic: bool,
    description: String,
    model_id: String,
    dimensions: i32,
    chunk_rows: usize,
    document_rows: usize,
    baseline_version: u64,
    broken_version: u64,
    refs: BTreeMap<String, String>,
    scenarios: Vec<Scenario>,
    judged_query_file: String,
    search_lab_judgment_file: String,
    rag_trace_file: String,
    full_text_index_column: String,
    vector_index: VectorIndex,
}

#[derive(Serialize)]
struct VectorIndex {
    name: &'static str,
    column: &'static str,
    index_type: &'static str,
    metric: &'static str,
    num_partitions: u32,
    num_sub_vectors: u32,
    /// Judged queries whose chunk approximate search (default probes, no
    /// refine) still ranks first, measured at the good release.
    approximate_rank_one: usize,
    exact_rank_one: usize,
    judged_queries: usize,
    approximate_miss: ApproximateMiss,
}

/// The judged query approximate search ranks worst at the bad release (the
/// version the Search tab opens on), for an exact-vs-approximate Search Lab
/// run whose quality metrics differ.
#[derive(Serialize, Clone)]
struct ApproximateMiss {
    query_id: String,
    vector: Vec<f32>,
    relevant_chunk_id: String,
    filter: String,
    version: u64,
    exact_rank: Option<usize>,
    /// `None`: not in the approximate top 5.
    approximate_rank: Option<usize>,
    judgment_file: &'static str,
}

/// One JSON Lines qrels record, the format Search Lab imports.
#[derive(Serialize)]
struct QrelsRecord<'a> {
    query_id: &'a str,
    record_id: String,
    grade: u32,
}

#[derive(Serialize)]
struct Scenario {
    id: String,
    fault: String,
    query_id: String,
    expected_id: String,
    baseline_version: u64,
    broken_version: u64,
    baseline_rank: Option<usize>,
    broken_rank: Option<usize>,
    candidate_rank: Option<usize>,
    baseline_filter: String,
    candidate_filter: String,
}

#[derive(Serialize)]
struct JudgedQuery {
    query_id: String,
    query_group: String,
    vector: Vec<f32>,
    relevant_chunk_id: String,
    grade: u32,
    explanation: String,
    required: bool,
    baseline_filter: String,
    candidate_filter: String,
    baseline_rank: Option<usize>,
    broken_rank: Option<usize>,
    candidate_rank: Option<usize>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (output, overwrite) = arguments()?;
    prepare_output(&output, overwrite)?;
    let rows = chunks(DEFAULT_ROWS);
    let connection = lancedb::connect(path(&output)?).execute().await?;
    create_documents(&connection, &rows).await?;
    create_chunks(&connection, rows.clone()).await?;
    let table = connection.open_table("chunks").execute().await?;
    // A native full-text (BM25) index, so full-text and hybrid search work
    // on the demo. Built before the baseline so both releases carry it.
    table
        .create_index(&[FULL_TEXT_COLUMN], Index::FTS(Default::default()))
        .execute()
        .await?;
    // An IVF_PQ vector index, so approximate search and an Approximate
    // Search Lab lane work; also built before the baseline.
    table
        .create_index(
            &["vector"],
            Index::IvfPq(
                IvfPqIndexBuilder::default()
                    .distance_type(lancedb::DistanceType::L2)
                    .num_partitions(VECTOR_INDEX_PARTITIONS)
                    .num_sub_vectors(VECTOR_INDEX_SUB_VECTORS),
            ),
        )
        .name(VECTOR_INDEX_NAME.to_owned())
        .execute()
        .await?;
    let baseline_version = table.version().await?;
    let update = table
        .update()
        .only_if("chunk_id = 'chunk-00042'")
        .column("region", "'CA'")
        .execute()
        .await?;
    if update.rows_updated != 1 {
        return Err(format!(
            "demo update affected {} rows instead of one",
            update.rows_updated
        )
        .into());
    }
    let broken_version = table.version().await?;
    if broken_version <= baseline_version {
        return Err("demo corruption did not create a new dataset version".into());
    }
    // Named versions, so the explorer and Time Machine show both releases
    // without a setup step. Tags add no dataset version.
    let mut tags = table.tags().await?;
    tags.create(GOOD_TAG, baseline_version).await?;
    tags.create(BAD_TAG, broken_version).await?;
    drop(tags);
    drop(table);

    let adapter = LanceAdapter::open_embedded(&output).await?;
    let mut queries = Vec::new();
    let mut approximate_rank_one = 0;
    let mut approximate_miss: Option<ApproximateMiss> = None;
    for (query_index, row_index) in std::iter::once(42)
        .chain((0..DEFAULT_ROWS).step_by(83).take(QUERY_COUNT - 1))
        .enumerate()
    {
        let row = &rows[row_index];
        let id = format!("query-{query_index:03}");
        let group = if row_index == 42 {
            "exact_error_code"
        } else if row_index % 3 == 0 {
            "version_specific"
        } else if row_index % 3 == 1 {
            "semantic"
        } else {
            "filtered"
        };
        // The filtered group is exactly the EU rows (row_index % 3 == 2), so
        // a US/CA filter would drop the expected chunk; filter on EU instead.
        let (baseline_filter, candidate_filter) = if row_index == 42 {
            ("region = 'US'", "region IN ('US', 'CA')")
        } else if group == "filtered" {
            ("region = 'EU'", "region = 'EU'")
        } else {
            ("region IN ('US', 'CA')", "region IN ('US', 'CA')")
        };
        let baseline_rank = rank(&adapter, row, baseline_version, baseline_filter).await?;
        if rank_with(
            &adapter,
            row,
            baseline_version,
            baseline_filter,
            SearchMode::Approximate,
        )
        .await?
            == Some(1)
        {
            approximate_rank_one += 1;
        }
        let broken_rank = rank(&adapter, row, broken_version, baseline_filter).await?;
        if row_index != 42 && broken_rank == Some(1) {
            let approximate_rank = rank_with(
                &adapter,
                row,
                broken_version,
                baseline_filter,
                SearchMode::Approximate,
            )
            .await?;
            if approximate_miss.as_ref().is_none_or(|worst| {
                miss_order(approximate_rank) > miss_order(worst.approximate_rank)
            }) {
                approximate_miss = Some(ApproximateMiss {
                    query_id: id.clone(),
                    vector: row.vector.to_vec(),
                    relevant_chunk_id: row.id.clone(),
                    filter: baseline_filter.to_owned(),
                    version: broken_version,
                    exact_rank: broken_rank,
                    approximate_rank,
                    judgment_file: SEARCH_LAB_APPROXIMATE_MISS_FILE,
                });
            }
        }
        let candidate_rank = rank(&adapter, row, broken_version, candidate_filter).await?;
        queries.push(JudgedQuery {
            query_id: id,
            query_group: group.to_owned(),
            vector: row.vector.to_vec(),
            relevant_chunk_id: row.id.clone(),
            grade: if row_index == 42 { 2 } else { 1 },
            explanation: if row_index == 42 {
                "E-417 firmware recovery is the answer-bearing chunk; the broken release moves it from US to CA.".to_owned()
            } else {
                "The query vector was copied from this stable chunk; exact search should retrieve that same chunk.".to_owned()
            },
            required: true,
            baseline_filter: baseline_filter.to_owned(),
            candidate_filter: candidate_filter.to_owned(),
            baseline_rank,
            broken_rank,
            candidate_rank,
        });
    }

    let target = queries
        .iter()
        .find(|query| query.relevant_chunk_id == "chunk-00042")
        .ok_or("the E-417 target query was not generated")?;
    if target.baseline_rank != Some(1)
        || target.broken_rank.is_some()
        || target.candidate_rank != Some(1)
    {
        return Err(format!(
            "seeded E-417 scenario has unexpected ranks: baseline={:?}, broken={:?}, candidate={:?}",
            target.baseline_rank, target.broken_rank, target.candidate_rank
        ).into());
    }
    for query in &queries {
        if query.baseline_rank != Some(1) || query.candidate_rank != Some(1) {
            return Err(format!(
                "query {} is not rank one in both good configurations",
                query.query_id
            )
            .into());
        }
    }
    let judgments = serde_json::to_vec_pretty(&queries)?;
    fs::write(output.join("judgments.json"), judgments)?;
    fs::write(
        output.join(SEARCH_LAB_JUDGMENT_FILE),
        search_lab_judgments()?,
    )?;
    let approximate_miss = approximate_miss
        .filter(|miss| miss.approximate_rank != Some(1))
        .ok_or("approximate search ranked every judged query first; the index is too fine to show a miss")?;
    fs::write(
        output.join(SEARCH_LAB_APPROXIMATE_MISS_FILE),
        qrels_lines([QrelsRecord {
            query_id: SEARCH_LAB_QUERY_ID,
            record_id: approximate_miss.relevant_chunk_id.clone(),
            grade: 2,
        }])?,
    )?;
    fs::create_dir_all(output.join(RAG_TRACE_DIR))?;
    fs::write(
        output.join(RAG_TRACE_DIR).join(RAG_TRACE_FILE),
        rag_traces(baseline_version, broken_version, &rows[42].vector)?,
    )?;
    let manifest = Manifest {
        schema_version: 1,
        generator: GENERATOR_ID,
        synthetic: true,
        description: "Acme support knowledge base with hand-constructed artificial vectors, not a model-quality benchmark.".to_owned(),
        model_id: MODEL_ID.to_owned(),
        dimensions: DIMENSIONS,
        chunk_rows: rows.len(),
        document_rows: DEFAULT_ROWS / 4,
        baseline_version,
        broken_version,
        refs: BTreeMap::from([
            (GOOD_TAG.to_owned(), format!("tag on chunks version {baseline_version}")),
            (BAD_TAG.to_owned(), format!("tag on chunks version {broken_version}")),
            ("candidate".to_owned(), "bad-release with the candidate region filter".to_owned()),
        ]),
        scenarios: vec![Scenario {
            id: "e417-region-filter".to_owned(),
            fault: "The answer-bearing chunk moved from US to CA while the failing query kept region = 'US'.".to_owned(),
            query_id: target.query_id.clone(),
            expected_id: target.relevant_chunk_id.clone(),
            baseline_version,
            broken_version,
            baseline_rank: target.baseline_rank,
            broken_rank: target.broken_rank,
            candidate_rank: target.candidate_rank,
            baseline_filter: target.baseline_filter.clone(),
            candidate_filter: target.candidate_filter.clone(),
        }],
        judged_query_file: "judgments.json".to_owned(),
        search_lab_judgment_file: SEARCH_LAB_JUDGMENT_FILE.to_owned(),
        rag_trace_file: format!("{RAG_TRACE_DIR}/{RAG_TRACE_FILE}"),
        full_text_index_column: FULL_TEXT_COLUMN.to_owned(),
        vector_index: VectorIndex {
            name: VECTOR_INDEX_NAME,
            column: "vector",
            index_type: "IVF_PQ",
            metric: "l2",
            num_partitions: VECTOR_INDEX_PARTITIONS,
            num_sub_vectors: VECTOR_INDEX_SUB_VECTORS,
            approximate_rank_one,
            exact_rank_one: queries.len(),
            judged_queries: queries.len(),
            approximate_miss: approximate_miss.clone(),
        },
    };
    fs::write(
        output.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    println!(
        "Generated synthetic Lance Studio demo at {}",
        output.display()
    );
    println!("Raw dataset: {}", output.join("chunks.lance").display());
    println!("Embedded LanceDB: {}", output.display());
    println!(
        "Good release: version {baseline_version} (tag {GOOD_TAG}); bad release: version {broken_version} (tag {BAD_TAG})"
    );
    println!(
        "Vector index {VECTOR_INDEX_NAME}: approximate search ranks {approximate_rank_one} of {} judged queries first (exact: all)",
        queries.len()
    );
    println!("E-417 query vector: {:?}", rows[42].vector);
    println!(
        "Approximate miss: {} (chunk {}, filter {}) ranks {:?} exact and {:?} approximate at version {}; judgments in {}",
        approximate_miss.query_id,
        approximate_miss.relevant_chunk_id,
        approximate_miss.filter,
        approximate_miss.exact_rank,
        approximate_miss.approximate_rank,
        approximate_miss.version,
        approximate_miss.judgment_file
    );
    println!("Approximate miss vector: {:?}", approximate_miss.vector);
    Ok(())
}

fn arguments() -> Result<(PathBuf, bool), Box<dyn std::error::Error>> {
    let mut output = None;
    let mut overwrite = false;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--output" => {
                output = Some(PathBuf::from(
                    args.next().ok_or("--output needs a directory")?,
                ))
            }
            "--overwrite" => overwrite = true,
            "--help" | "-h" => {
                println!(
                    "Usage: generate-studio-demo --output <new-directory> [--overwrite]\nGenerates 5,120 synthetic support chunks and 60 judged queries with measured ranks."
                );
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {argument}").into()),
        }
    }
    Ok((output.ok_or("--output is required")?, overwrite))
}

fn prepare_output(output: &Path, overwrite: bool) -> Result<(), Box<dyn std::error::Error>> {
    if output.exists() {
        if !overwrite {
            return Err("output already exists; choose a new directory or explicitly pass --overwrite for a prior generated demo".into());
        }
        verify_marker(output)?;
        for name in [
            "chunks.lance",
            "documents.lance",
            "manifest.json",
            "judgments.json",
            SEARCH_LAB_JUDGMENT_FILE,
            SEARCH_LAB_APPROXIMATE_MISS_FILE,
            RAG_TRACE_DIR,
        ] {
            let path = output.join(name);
            if path.is_dir() {
                fs::remove_dir_all(path)?;
            } else if path.exists() {
                fs::remove_file(path)?;
            }
        }
    }
    fs::create_dir_all(output)?;
    Ok(())
}

/// Judgments for Search Lab's `lance.current_search` query when that search
/// is the E-417 vector: the answer-bearing chunk is highly relevant and the
/// four near-duplicate distractors (`chunk-00043`..`chunk-00046`) are not.
fn search_lab_judgments() -> Result<String, serde_json::Error> {
    let records = std::iter::once(QrelsRecord {
        query_id: SEARCH_LAB_QUERY_ID,
        record_id: "chunk-00042".to_owned(),
        grade: 2,
    })
    .chain((43..47).map(|index| QrelsRecord {
        query_id: SEARCH_LAB_QUERY_ID,
        record_id: format!("chunk-{index:05}"),
        grade: 0,
    }));
    qrels_lines(records)
}

fn qrels_lines<'a>(
    records: impl IntoIterator<Item = QrelsRecord<'a>>,
) -> Result<String, serde_json::Error> {
    let mut lines = String::new();
    for record in records {
        lines.push_str(&serde_json::to_string(&record)?);
        lines.push('\n');
    }
    Ok(lines)
}

/// Worse approximate ranks sort higher; missing the top 5 is worst.
fn miss_order(rank: Option<usize>) -> usize {
    rank.unwrap_or(usize::MAX)
}

/// The checked-in trace fixture with each trace's dataset version (and its
/// retrieved chunks' versions) set to the release it ran on here, and the
/// E-417 traces carrying the E-417 query vector, as an application that
/// records its query embedding would.
fn rag_traces(
    baseline_version: u64,
    broken_version: u64,
    e417_vector: &[f32],
) -> Result<String, serde_json::Error> {
    let mut lines = String::new();
    for line in RAG_TRACE_FIXTURE
        .lines()
        .filter(|line| !line.trim().is_empty())
    {
        let mut trace: serde_json::Value = serde_json::from_str(line)?;
        let version = if trace["trace_id"] == BAD_RELEASE_TRACE_ID {
            broken_version
        } else {
            baseline_version
        };
        if let Some(dataset) = trace
            .get_mut("dataset")
            .and_then(|value| value.as_object_mut())
        {
            dataset.insert("version".to_owned(), version.into());
        }
        if trace["trace_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("acme-e417-"))
            && let Some(query) = trace
                .get_mut("query")
                .and_then(|value| value.as_object_mut())
        {
            query.insert("vector".to_owned(), serde_json::json!(e417_vector));
        }
        if let Some(chunks) = trace
            .pointer_mut("/retrieval/chunks")
            .and_then(|value| value.as_array_mut())
        {
            for chunk in chunks.iter_mut().filter_map(|chunk| chunk.as_object_mut()) {
                if chunk.contains_key("dataset_version") {
                    chunk.insert("dataset_version".to_owned(), version.into());
                }
            }
        }
        lines.push_str(&serde_json::to_string(&trace)?);
        lines.push('\n');
    }
    Ok(lines)
}

/// `--overwrite` removes a directory, so it only proceeds when the manifest
/// in it was written by this generator.
fn verify_marker(output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let marker = output.join("manifest.json");
    if !marker.is_file() {
        return Err(
            "--overwrite is allowed only for a directory containing this generator's manifest.json"
                .into(),
        );
    }
    let value: serde_json::Value = serde_json::from_slice(&fs::read(marker)?)?;
    if value.get("generator").and_then(serde_json::Value::as_str) != Some(GENERATOR_ID) {
        return Err("--overwrite refuses a manifest belonging to another generator".into());
    }
    Ok(())
}

fn path(output: &Path) -> Result<&str, Box<dyn std::error::Error>> {
    output
        .to_str()
        .ok_or_else(|| "demo output path is not valid Unicode".into())
}

fn chunks(count: usize) -> Vec<Chunk> {
    (0..count)
        .map(|index| {
            let id = format!("chunk-{index:05}");
            let vector = if index == 42 {
                [0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            } else if (43..47).contains(&index) {
                [0.0, 0.98, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            } else {
                let cluster = (index % 64) as f32;
                [
                    2.0 + (index / 64) as f32,
                    cluster * 0.01,
                    (index % 7) as f32 * 0.02,
                    (index % 5) as f32 * 0.03,
                    (index % 11) as f32 * 0.01,
                    0.5,
                    (index % 13) as f32 * 0.02,
                    1.0,
                ]
            };
            let text = if index == 42 {
                Some("E-417 after a firmware update: disconnect the controller, hold reset for eight seconds, then install recovery package R2 before reconnecting.".to_owned())
            } else if (43..47).contains(&index) {
                Some("E-417 firmware troubleshooting distractor copied from an obsolete installation note; it does not contain the recovery steps.".to_owned())
            } else if index == 47 {
                None
            } else {
                Some(format!("Acme {} revision {} support note {} explains error E-{:03}, maintenance procedure {}, and recovery checks for region {}.", ["Atlas Router", "Beacon Controller", "Orbit Sensor"][index % 3], 1 + (index % 4), index, index % 500, index % 29, ["US", "CA", "EU"][index % 3]))
            };
            Chunk {
                id,
                document_id: format!("doc-{:05}", index / 4),
                section: ["installation", "recovery", "faq", "release-note"][index % 4].to_owned(),
                text,
                region: ["US", "CA", "EU"][index % 3].to_owned(),
                product: ["atlas-router", "beacon-controller", "orbit-sensor"][index % 3].to_owned(),
                revision: 1 + (index % 4) as i32,
                vector,
                source_offset: (index % 4) as i32 * 512,
            }
        })
        .collect()
}

fn chunk_batch(rows: &[Chunk]) -> Result<RecordBatch, Box<dyn std::error::Error>> {
    let element = Arc::new(Field::new("item", DataType::Float32, false));
    let schema = Arc::new(Schema::new(vec![
        Field::new("chunk_id", DataType::Utf8, false),
        Field::new("doc_id", DataType::Utf8, false),
        Field::new("section", DataType::Utf8, false),
        Field::new("text", DataType::Utf8, true),
        Field::new("region", DataType::Utf8, false),
        Field::new("product", DataType::Utf8, false),
        Field::new("revision", DataType::Int32, false),
        Field::new("model_id", DataType::Utf8, false),
        Field::new(
            "vector",
            DataType::FixedSizeList(element.clone(), DIMENSIONS),
            false,
        ),
        Field::new("source_offset", DataType::Int32, false),
    ]));
    let vector_values = Float32Array::from_iter_values(rows.iter().flat_map(|row| row.vector));
    let vectors = FixedSizeListArray::try_new(element, DIMENSIONS, Arc::new(vector_values), None)?;
    Ok(RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|row| row.id.as_str()),
            )),
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|row| row.document_id.as_str()),
            )),
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|row| row.section.as_str()),
            )),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|row| row.text.as_deref())
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|row| row.region.as_str()),
            )),
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|row| row.product.as_str()),
            )),
            Arc::new(Int32Array::from_iter_values(
                rows.iter().map(|row| row.revision),
            )),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|_| MODEL_ID))),
            Arc::new(vectors),
            Arc::new(Int32Array::from_iter_values(
                rows.iter().map(|row| row.source_offset),
            )),
        ],
    )?)
}

fn reader(batch: RecordBatch) -> Box<dyn arrow_array::RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

async fn create_chunks(
    connection: &Connection,
    rows: Vec<Chunk>,
) -> Result<(), Box<dyn std::error::Error>> {
    for (index, rows) in rows.chunks(256).enumerate() {
        let batch = chunk_batch(rows)?;
        let reader = reader(batch);
        if index == 0 {
            connection.create_table("chunks", reader).execute().await?;
        } else {
            connection
                .open_table("chunks")
                .execute()
                .await?
                .add(reader)
                .execute()
                .await?;
        }
    }
    Ok(())
}

async fn create_documents(
    connection: &Connection,
    rows: &[Chunk],
) -> Result<(), Box<dyn std::error::Error>> {
    let count = rows.len() / 4;
    let schema = Arc::new(Schema::new(vec![
        Field::new("doc_id", DataType::Utf8, false),
        Field::new("title", DataType::Utf8, false),
        Field::new("product", DataType::Utf8, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("revision", DataType::Int32, false),
        Field::new("source_uri", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(StringArray::from_iter_values(
                (0..count).map(|index| format!("doc-{index:05}")),
            )),
            Arc::new(StringArray::from_iter_values(
                (0..count).map(|index| format!("Acme support manual {index:05}")),
            )),
            Arc::new(StringArray::from_iter_values((0..count).map(|index| {
                ["atlas-router", "beacon-controller", "orbit-sensor"][index % 3]
            }))),
            Arc::new(StringArray::from_iter_values(
                (0..count).map(|index| ["US", "CA", "EU"][index % 3]),
            )),
            Arc::new(Int32Array::from_iter_values(
                (0..count).map(|index| 1 + (index % 4) as i32),
            )),
            Arc::new(StringArray::from_iter_values(
                (0..count).map(|index| format!("synthetic://acme/manuals/{index:05}")),
            )),
        ],
    )?;
    connection
        .create_table("documents", reader(batch))
        .execute()
        .await?;
    Ok(())
}

async fn rank(
    adapter: &LanceAdapter,
    row: &Chunk,
    version: u64,
    filter: &str,
) -> Result<Option<usize>, Box<dyn std::error::Error>> {
    rank_with(adapter, row, version, filter, SearchMode::Exact).await
}

async fn rank_with(
    adapter: &LanceAdapter,
    row: &Chunk,
    version: u64,
    filter: &str,
    mode: SearchMode,
) -> Result<Option<usize>, Box<dyn std::error::Error>> {
    let mut request = SearchRequest::new("chunks", "vector", row.vector.to_vec());
    request.version = Some(version);
    request.k = 5;
    request.mode = mode;
    request.metric = DistanceMetric::L2;
    request.projection = vec!["chunk_id".to_owned()];
    request.filter = Some(filter.to_owned());
    let result = adapter.search(request, Default::default()).await?;
    let batches = result.stream.try_collect::<Vec<_>>().await?;
    let mut hits = Vec::new();
    for batch in batches {
        let ids = batch.column(0).as_string::<i32>();
        for index in 0..batch.num_rows() {
            hits.push(ids.value(index).to_owned());
        }
    }
    if std::env::var_os("SQLLY_LANCE_DEMO_DEBUG").is_some() {
        eprintln!("{} version {version} filter {filter}: {hits:?}", row.id);
    }
    Ok(hits
        .iter()
        .position(|id| id == &row.id)
        .map(|index| index + 1))
}
