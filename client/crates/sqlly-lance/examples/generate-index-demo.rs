#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{
    BooleanArray, FixedSizeListArray, Float32Array, Int32Array, RecordBatch, RecordBatchIterator,
    StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use lancedb::index::{Index, vector::IvfFlatIndexBuilder};
use serde::Serialize;
use sqlly_lance::{
    DistanceMetric, FilterSemantics, IndexMetadata, LanceAdapter, SearchExecution, SearchMode,
    SearchRequest,
};

const GENERATOR_ID: &str = "generate-index-demo";
const DEFAULT_ROWS: usize = 10_000;
const MIN_ROWS: usize = 256;
const MAX_ROWS: usize = 1_000_000;
const DEFAULT_DIMENSIONS: usize = 16;
const MIN_DIMENSIONS: usize = 8;
const MAX_DIMENSIONS: usize = 768;
const DEFAULT_BATCH_ROWS: usize = 8_192;
const MIN_BATCH_ROWS: usize = 256;
const MAX_BATCH_ROWS: usize = 65_536;
/// Rows up to this size keep the original partition rule (rows / 512, 1..=16).
const SMALL_INDEX_ROWS: usize = 100_000;
const SEED: u64 = 0x4c41_4e43_455f_4333;
const MODEL_ID: &str = "synthetic-splitmix-clusters-v1";
const SHIFTED_IDS: [usize; 4] = [9, 13, 14, 15];

#[derive(Clone)]
struct Row {
    id: String,
    cluster_id: i32,
    category: &'static str,
    region: &'static str,
    active: bool,
    score: i32,
    vector: Vec<f32>,
}

#[derive(Clone, Copy)]
struct Config {
    rows: usize,
    dimensions: usize,
    /// Rows generated and written per Arrow batch; bounds generator memory.
    batch_rows: usize,
    partitions: Option<u32>,
}

struct Arguments {
    output: PathBuf,
    overwrite: bool,
    config: Config,
}

#[derive(Serialize)]
struct Manifest {
    schema_version: u32,
    generator: &'static str,
    dataset: &'static str,
    synthetic: bool,
    description: &'static str,
    seed: u64,
    rows: usize,
    dimensions: usize,
    batch_rows: usize,
    table: &'static str,
    vector_column: &'static str,
    model: ArtificialModel,
    index: IndexRecipe,
    measured_indices: Vec<IndexMetadata>,
    versions: Versions,
    baseline_selectivity: Selectivity,
    shifted_selectivity: Selectivity,
    baseline_zero_vector_ids: Vec<String>,
    shifted_zero_vector_ids: Vec<String>,
    baseline_duplicate_vectors: Vec<DuplicateVectors>,
    shifted_duplicate_vectors: Vec<DuplicateVectors>,
    queries: Vec<MeasuredQuery>,
}

#[derive(Serialize)]
struct ArtificialModel {
    model_id: &'static str,
    artificial: bool,
    semantic_quality_benchmark: bool,
    construction: &'static str,
}

#[derive(Serialize)]
struct IndexRecipe {
    requested_variant: &'static str,
    name: &'static str,
    num_partitions: u32,
    distance_metric: &'static str,
}

#[derive(Serialize)]
struct Versions {
    baseline: u64,
    shifted: u64,
    row_count_each: usize,
    shifted_item_ids: Vec<String>,
    construction: &'static str,
}

#[derive(Default, Serialize)]
struct Selectivity {
    categories: BTreeMap<&'static str, usize>,
    regions: BTreeMap<&'static str, usize>,
    active: BTreeMap<String, usize>,
    clusters: BTreeMap<i32, usize>,
}

#[derive(Serialize)]
struct DuplicateVectors {
    item_ids: Vec<String>,
    vector: Vec<f32>,
}

#[derive(Serialize)]
struct MeasuredQuery {
    query_id: &'static str,
    dataset_version: u64,
    version_role: &'static str,
    query_item_id: String,
    query_vector: Vec<f32>,
    k: usize,
    filter: Option<String>,
    matching_rows: usize,
    known_neighbor_id: Option<String>,
    known_neighbor_l2_distance: Option<f32>,
    exact: MeasuredSearch,
    approximate: MeasuredSearch,
}

#[derive(Serialize)]
struct MeasuredSearch {
    execution: SearchExecution,
    filter_semantics: FilterSemantics,
    execution_plan: Option<String>,
    hits: Vec<MeasuredHit>,
}

#[derive(Serialize)]
struct MeasuredHit {
    rank: usize,
    item_id: String,
    distance: f32,
}

struct QuerySpec {
    id: &'static str,
    row_index: usize,
    shifted: bool,
    k: usize,
    filter: Option<&'static str>,
    known_neighbor: Option<usize>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(arguments) = parse_arguments(std::env::args().skip(1))? else {
        println!("{}", usage());
        return Ok(());
    };
    prepare_output(&arguments.output, arguments.overwrite)?;
    let manifest = generate(&arguments.output, arguments.config).await?;
    write_json(&arguments.output.join("manifest.json"), &manifest)?;
    println!(
        "Generated Dataset C with {} rows and {} dimensions at {}",
        manifest.rows,
        manifest.dimensions,
        arguments.output.display()
    );
    println!(
        "Raw dataset: {}",
        arguments.output.join("items.lance").display()
    );
    println!(
        "Baseline version {}; shifted version {}; measured {} queries in exact and approximate modes",
        manifest.versions.baseline,
        manifest.versions.shifted,
        manifest.queries.len()
    );
    Ok(())
}

async fn generate(output: &Path, config: Config) -> Result<Manifest, Box<dyn std::error::Error>> {
    let connection = lancedb::connect(path(output)?).execute().await?;
    connection
        .create_table("items", streaming_reader(config)?)
        .execute()
        .await?;
    let partitions = config
        .partitions
        .unwrap_or_else(|| index_partitions(config.rows));
    let table = connection.open_table("items").execute().await?;
    table
        .create_index(
            &["vector"],
            Index::IvfFlat(IvfFlatIndexBuilder::default().num_partitions(partitions)),
        )
        .name("items_vector_ivf_flat".to_owned())
        .execute()
        .await?;
    let table = connection.open_table("items").execute().await?;
    let baseline_version = table.version().await?;
    if table.count_rows(None).await? != config.rows {
        return Err("baseline row count differs from the generated rows".into());
    }

    let adapter = LanceAdapter::open_embedded(output).await?;
    let measured_indices = adapter
        .indexes("items", None, &Default::default())
        .await?
        .indices;
    if !measured_indices.iter().any(|index| {
        index.name == "items_vector_ivf_flat" && index.columns == ["vector".to_owned()]
    }) {
        return Err("the requested IVF_FLAT index is absent from measured index metadata".into());
    }
    drop(adapter);

    let predicate = SHIFTED_IDS
        .iter()
        .map(|index| format!("'{}'", item_id(*index)))
        .collect::<Vec<_>>()
        .join(", ");
    table.delete(&format!("item_id IN ({predicate})")).await?;
    let deleted = connection.open_table("items").execute().await?;
    if deleted.count_rows(None).await? != config.rows - SHIFTED_IDS.len() {
        return Err("shift construction did not delete exactly the controlled rows".into());
    }
    let replacements = SHIFTED_IDS
        .iter()
        .map(|index| shifted_row(config, *index))
        .collect::<Vec<_>>();
    deleted
        .add(reader(batch(&replacements, config.dimensions)?))
        .execute()
        .await?;
    let table = connection.open_table("items").execute().await?;
    let shifted_version = table.version().await?;
    if shifted_version <= baseline_version || table.count_rows(None).await? != config.rows {
        return Err("shift construction did not retain the same rows at a newer version".into());
    }
    drop(table);

    let adapter = LanceAdapter::open_embedded(output).await?;
    let specs = query_specs();
    let baseline_stats = measure(config, false);
    let shifted_stats = measure(config, true);
    let mut queries = Vec::with_capacity(specs.len());
    for spec in specs {
        let version = if spec.shifted {
            shifted_version
        } else {
            baseline_version
        };
        let query_row = &row(config, spec.row_index);
        let stats = if spec.shifted {
            &shifted_stats
        } else {
            &baseline_stats
        };
        let matching_rows = stats.matching.get(spec.id).copied().unwrap_or(0);
        let (known_neighbor_id, known_neighbor_l2_distance) = match spec.known_neighbor {
            Some(index) => {
                let neighbor = &if spec.shifted {
                    shifted_row(config, index)
                } else {
                    row(config, index)
                };
                (
                    Some(neighbor.id.clone()),
                    Some(l2_distance(&query_row.vector, &neighbor.vector)),
                )
            }
            None => (None, None),
        };
        let exact = search(
            &adapter,
            query_row,
            version,
            spec.k,
            spec.filter,
            SearchMode::Exact,
            partitions,
        )
        .await?;
        let approximate = search(
            &adapter,
            query_row,
            version,
            spec.k,
            spec.filter,
            SearchMode::Approximate,
            partitions,
        )
        .await?;
        queries.push(MeasuredQuery {
            query_id: spec.id,
            dataset_version: version,
            version_role: if spec.shifted { "shifted" } else { "baseline" },
            query_item_id: query_row.id.clone(),
            query_vector: query_row.vector.clone(),
            k: spec.k,
            filter: spec.filter.map(str::to_owned),
            matching_rows,
            known_neighbor_id,
            known_neighbor_l2_distance,
            exact,
            approximate,
        });
    }
    validate_measured_queries(&queries)?;

    Ok(Manifest {
        schema_version: 1,
        generator: GENERATOR_ID,
        dataset: "C",
        synthetic: true,
        description: "Deterministic vector index stress data; all expected hits and index metadata were measured against the generated LanceDB table.",
        seed: SEED,
        rows: config.rows,
        dimensions: config.dimensions,
        batch_rows: config.batch_rows,
        table: "items",
        vector_column: "vector",
        model: ArtificialModel {
            model_id: MODEL_ID,
            artificial: true,
            semantic_quality_benchmark: false,
            construction: "SplitMix64-derived jitter around 32 integer cluster centers, plus controlled zero, duplicate, near-neighbor, and shifted vectors. Rows are generated per index and streamed to storage in bounded batches.",
        },
        index: IndexRecipe {
            requested_variant: "IVF_FLAT",
            name: "items_vector_ivf_flat",
            num_partitions: partitions,
            distance_metric: "l2",
        },
        measured_indices,
        versions: Versions {
            baseline: baseline_version,
            shifted: shifted_version,
            row_count_each: config.rows,
            shifted_item_ids: SHIFTED_IDS.iter().map(|index| item_id(*index)).collect(),
            construction: "The baseline is indexed, then four stable IDs are deleted and reinserted with controlled vector or metadata changes; both versions retain the same row count.",
        },
        baseline_selectivity: baseline_stats.selectivity,
        shifted_selectivity: shifted_stats.selectivity,
        baseline_zero_vector_ids: baseline_stats.zero_vector_ids,
        shifted_zero_vector_ids: shifted_stats.zero_vector_ids,
        baseline_duplicate_vectors: baseline_stats.duplicate_vectors,
        shifted_duplicate_vectors: shifted_stats.duplicate_vectors,
        queries,
    })
}

fn item_id(index: usize) -> String {
    format!("item-{index:05}")
}

fn jittered_vector(config: Config, index: usize) -> Vec<f32> {
    let cluster = index % 32;
    (0..config.dimensions)
        .map(|dimension| {
            let center = ((cluster * 31 + dimension * 17) % 21) as f32 * 0.15 - 1.5;
            let random = splitmix64(SEED ^ ((index as u64) << 16) ^ (dimension as u64));
            let unit = (random >> 40) as f32 / 16_777_216.0;
            center + (unit - 0.5) * 0.08
        })
        .collect()
}

/// Baseline row `index`, computed on demand so no generator pass ever holds
/// the whole table. Rows 0..=10 carry the controlled cases.
fn row(config: Config, index: usize) -> Row {
    let mut row = Row {
        id: item_id(index),
        cluster_id: (index % 32) as i32,
        category: CATEGORIES[index % CATEGORIES.len()],
        region: REGIONS[index % REGIONS.len()],
        active: index.is_multiple_of(2),
        score: ((index * 37) % 1001) as i32,
        vector: jittered_vector(config, index),
    };
    if (6..11).contains(&index) {
        row.category = "anchor";
        row.region = "lab";
        row.active = true;
    }
    match index {
        0 | 1 => row.vector.fill(0.0),
        3 => row.vector = jittered_vector(config, 2),
        5 => {
            row.vector = jittered_vector(config, 4);
            row.vector[0] += 0.01;
        }
        6 => row.vector.fill(8.0),
        7 => {
            row.vector.fill(8.0);
            row.vector[0] += 0.125;
        }
        8 => row.vector.fill(-8.0),
        9 => {
            row.vector.fill(-8.0);
            row.vector[0] += 0.125;
        }
        10 => {
            row.vector.fill(-8.0);
            row.vector[0] += 0.25;
        }
        _ => {}
    }
    row
}

/// Row `index` in the shifted version: only `SHIFTED_IDS` differ.
fn shifted_row(config: Config, index: usize) -> Row {
    let mut row = row(config, index);
    match index {
        9 => row.vector.fill(9.0),
        13 => row.vector.fill(0.0),
        14 => {
            row.vector = self::row(config, 2).vector;
            row.category = "shifted";
            row.region = "lab";
        }
        15 => {
            row.vector = self::row(config, 4).vector;
            row.active = !row.active;
        }
        _ => {}
    }
    row
}

const CATEGORIES: [&str; 8] = [
    "category-0",
    "category-1",
    "category-2",
    "category-3",
    "category-4",
    "category-5",
    "category-6",
    "category-7",
];
const REGIONS: [&str; 4] = ["region-0", "region-1", "region-2", "region-3"];

fn query_specs() -> Vec<QuerySpec> {
    vec![
        QuerySpec {
            id: "anchor-known-neighbor",
            row_index: 6,
            shifted: false,
            k: 4,
            filter: None,
            known_neighbor: Some(7),
        },
        QuerySpec {
            id: "zero-duplicates",
            row_index: 0,
            shifted: false,
            k: 4,
            filter: None,
            known_neighbor: Some(1),
        },
        QuerySpec {
            id: "nonzero-duplicates",
            row_index: 2,
            shifted: false,
            k: 4,
            filter: None,
            known_neighbor: Some(3),
        },
        QuerySpec {
            id: "near-neighbor",
            row_index: 4,
            shifted: false,
            k: 4,
            filter: None,
            known_neighbor: Some(5),
        },
        QuerySpec {
            id: "selective-anchor-filter",
            row_index: 6,
            shifted: false,
            k: 4,
            filter: Some("category = 'anchor' AND active = true"),
            known_neighbor: Some(7),
        },
        QuerySpec {
            id: "baseline-shifted-neighbor",
            row_index: 8,
            shifted: false,
            k: 4,
            filter: None,
            known_neighbor: Some(9),
        },
        QuerySpec {
            id: "shifted-neighbor",
            row_index: 8,
            shifted: true,
            k: 4,
            filter: None,
            known_neighbor: Some(10),
        },
        QuerySpec {
            id: "shifted-zero-duplicates",
            row_index: 0,
            shifted: true,
            k: 5,
            filter: None,
            known_neighbor: Some(13),
        },
        QuerySpec {
            id: "cluster-and-region-filter",
            row_index: 40,
            shifted: false,
            k: 4,
            filter: Some("cluster_id = 8 AND region = 'region-0'"),
            known_neighbor: None,
        },
    ]
}

async fn search(
    adapter: &LanceAdapter,
    row: &Row,
    version: u64,
    k: usize,
    filter: Option<&str>,
    mode: SearchMode,
    partitions: u32,
) -> Result<MeasuredSearch, Box<dyn std::error::Error>> {
    let mut request = SearchRequest::new("items", "vector", row.vector.clone());
    request.version = Some(version);
    request.k = k;
    request.mode = mode;
    request.metric = DistanceMetric::L2;
    request.projection = vec!["item_id".to_owned()];
    request.filter = filter.map(str::to_owned);
    if mode == SearchMode::Approximate {
        request.nprobes = Some(partitions);
    }
    let result = adapter.search(request, Default::default()).await?;
    let provenance = result.provenance;
    let batches = result.stream.try_collect::<Vec<_>>().await?;
    let mut hits = Vec::new();
    for batch in batches {
        let ids = batch
            .column_by_name("item_id")
            .ok_or("item_id missing")?
            .as_string::<i32>();
        let distances = batch
            .column_by_name("_distance")
            .ok_or("_distance missing")?
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or("_distance is not Float32")?;
        for index in 0..batch.num_rows() {
            hits.push(MeasuredHit {
                rank: hits.len() + 1,
                item_id: ids.value(index).to_owned(),
                distance: distances.value(index),
            });
        }
    }
    Ok(MeasuredSearch {
        execution: provenance.execution,
        filter_semantics: provenance.filter,
        execution_plan: provenance.execution_plan,
        hits,
    })
}

fn validate_measured_queries(queries: &[MeasuredQuery]) -> Result<(), Box<dyn std::error::Error>> {
    for query in queries {
        if query.exact.execution != SearchExecution::Exact
            || query.approximate.execution != SearchExecution::Ann
        {
            return Err(format!(
                "query {} did not use the requested exact and indexed execution paths",
                query.query_id
            )
            .into());
        }
        if query.exact.hits.is_empty() || query.approximate.hits.is_empty() {
            return Err(format!("query {} returned no measured hits", query.query_id).into());
        }
    }
    require_rank(queries, "anchor-known-neighbor", "item-00006", 1)?;
    require_rank(queries, "anchor-known-neighbor", "item-00007", 2)?;
    require_rank(queries, "selective-anchor-filter", "item-00006", 1)?;
    require_rank(queries, "selective-anchor-filter", "item-00007", 2)?;
    require_rank(queries, "baseline-shifted-neighbor", "item-00008", 1)?;
    require_rank(queries, "baseline-shifted-neighbor", "item-00009", 2)?;
    require_rank(queries, "shifted-neighbor", "item-00008", 1)?;
    require_rank(queries, "shifted-neighbor", "item-00010", 2)?;
    require_zero_pair(queries, "zero-duplicates", "item-00000", "item-00001")?;
    require_zero_pair(queries, "nonzero-duplicates", "item-00002", "item-00003")?;
    let shifted_zero = queries
        .iter()
        .find(|query| query.query_id == "shifted-zero-duplicates")
        .ok_or("shifted zero query missing")?;
    for id in ["item-00000", "item-00001", "item-00013"] {
        if !shifted_zero
            .exact
            .hits
            .iter()
            .any(|hit| hit.item_id == id && hit.distance == 0.0)
        {
            return Err(format!("shifted zero search did not return {id} at zero distance").into());
        }
    }
    Ok(())
}

fn require_rank(
    queries: &[MeasuredQuery],
    query_id: &str,
    item_id: &str,
    rank: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let query = queries
        .iter()
        .find(|query| query.query_id == query_id)
        .ok_or("required query missing")?;
    if query
        .exact
        .hits
        .get(rank - 1)
        .map(|hit| hit.item_id.as_str())
        != Some(item_id)
    {
        return Err(format!(
            "query {query_id} did not place {item_id} at exact rank {rank}: {:?}",
            query
                .exact
                .hits
                .iter()
                .map(|hit| &hit.item_id)
                .collect::<Vec<_>>()
        )
        .into());
    }
    Ok(())
}

fn require_zero_pair(
    queries: &[MeasuredQuery],
    query_id: &str,
    first: &str,
    second: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let query = queries
        .iter()
        .find(|query| query.query_id == query_id)
        .ok_or("required query missing")?;
    let pair = query
        .exact
        .hits
        .iter()
        .take(2)
        .map(|hit| hit.item_id.as_str())
        .collect::<BTreeSet<_>>();
    if pair != BTreeSet::from([first, second])
        || query
            .exact
            .hits
            .iter()
            .take(2)
            .any(|hit| hit.distance != 0.0)
    {
        return Err(
            format!("query {query_id} did not return its controlled duplicate pair").into(),
        );
    }
    Ok(())
}

fn batch(rows: &[Row], dimensions: usize) -> Result<RecordBatch, Box<dyn std::error::Error>> {
    let dimensions = i32::try_from(dimensions)?;
    let element = Arc::new(Field::new("item", DataType::Float32, false));
    let schema = Arc::new(Schema::new(vec![
        Field::new("item_id", DataType::Utf8, false),
        Field::new("cluster_id", DataType::Int32, false),
        Field::new("category", DataType::Utf8, false),
        Field::new("region", DataType::Utf8, false),
        Field::new("active", DataType::Boolean, false),
        Field::new("score", DataType::Int32, false),
        Field::new("model_id", DataType::Utf8, false),
        Field::new(
            "vector",
            DataType::FixedSizeList(element.clone(), dimensions),
            false,
        ),
    ]));
    let values =
        Float32Array::from_iter_values(rows.iter().flat_map(|row| row.vector.iter().copied()));
    let vectors = FixedSizeListArray::try_new(element, dimensions, Arc::new(values), None)?;
    Ok(RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|row| row.id.as_str()),
            )),
            Arc::new(Int32Array::from_iter_values(
                rows.iter().map(|row| row.cluster_id),
            )),
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|row| row.category),
            )),
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|row| row.region),
            )),
            Arc::new(BooleanArray::from(
                rows.iter().map(|row| row.active).collect::<Vec<_>>(),
            )),
            Arc::new(Int32Array::from_iter_values(
                rows.iter().map(|row| row.score),
            )),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|_| MODEL_ID))),
            Arc::new(vectors),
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

/// Lazily generates `batch_rows` rows at a time, so a 1M x 768 table is
/// written without materializing more than one batch.
fn streaming_reader(
    config: Config,
) -> Result<Box<dyn arrow_array::RecordBatchReader + Send>, Box<dyn std::error::Error>> {
    let schema = batch(&[row(config, 0)], config.dimensions)?.schema();
    let starts = (0..config.rows).step_by(config.batch_rows);
    let batches = starts.map(move |start| {
        let end = (start + config.batch_rows).min(config.rows);
        let rows: Vec<Row> = (start..end).map(|index| row(config, index)).collect();
        batch(&rows, config.dimensions)
            .map_err(|error| arrow_schema::ArrowError::ExternalError(error.to_string().into()))
    });
    Ok(Box::new(RecordBatchIterator::new(batches, schema)))
}

#[derive(Default)]
struct VersionStats {
    selectivity: Selectivity,
    zero_vector_ids: Vec<String>,
    duplicate_vectors: Vec<DuplicateVectors>,
    /// Matching row counts per query id, for the query's filter.
    matching: BTreeMap<&'static str, usize>,
}

/// One streaming pass over a version: selectivity, zero vectors, exact
/// duplicate vectors and per-query filter counts. Duplicates are found by
/// a 64-bit fingerprint and then confirmed by comparing the regenerated
/// vectors bit for bit, so a fingerprint collision is never reported.
fn measure(config: Config, shifted: bool) -> VersionStats {
    let generate = |index| {
        if shifted {
            shifted_row(config, index)
        } else {
            row(config, index)
        }
    };
    let specs = query_specs();
    let mut stats = VersionStats::default();
    let mut first_seen: HashMap<u64, usize> = HashMap::new();
    let mut candidates: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for index in 0..config.rows {
        let row = generate(index);
        count_selectivity(&mut stats.selectivity, &row);
        if row.vector.iter().all(|value| *value == 0.0) {
            stats.zero_vector_ids.push(row.id.clone());
        }
        for spec in &specs {
            if spec.shifted == shifted && matches_filter(&row, spec.filter) {
                *stats.matching.entry(spec.id).or_default() += 1;
            }
        }
        let fingerprint = vector_fingerprint(&row.vector);
        match first_seen.get(&fingerprint) {
            Some(first) => {
                candidates.entry(*first).or_default().insert(index);
            }
            None => {
                first_seen.insert(fingerprint, index);
            }
        }
    }
    for (first, others) in candidates {
        let vector = generate(first).vector;
        let bits = |values: &[f32]| {
            values
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        let mut ids = vec![item_id(first)];
        ids.extend(
            others
                .into_iter()
                .filter(|other| bits(&generate(*other).vector) == bits(&vector))
                .map(item_id),
        );
        if ids.len() > 1 {
            stats.duplicate_vectors.push(DuplicateVectors {
                item_ids: ids,
                vector,
            });
        }
    }
    stats
}

fn vector_fingerprint(vector: &[f32]) -> u64 {
    vector.iter().fold(0x243f_6a88_85a3_08d3, |hash, value| {
        splitmix64(hash ^ u64::from(value.to_bits()))
    })
}

fn count_selectivity(selectivity: &mut Selectivity, row: &Row) {
    *selectivity.categories.entry(row.category).or_default() += 1;
    *selectivity.regions.entry(row.region).or_default() += 1;
    *selectivity
        .active
        .entry(row.active.to_string())
        .or_default() += 1;
    *selectivity.clusters.entry(row.cluster_id).or_default() += 1;
}

fn matches_filter(row: &Row, filter: Option<&str>) -> bool {
    match filter {
        None => true,
        Some("category = 'anchor' AND active = true") => row.category == "anchor" && row.active,
        Some("cluster_id = 8 AND region = 'region-0'") => {
            row.cluster_id == 8 && row.region == "region-0"
        }
        Some(_) => unreachable!("query specs use only measured filter evaluators"),
    }
}

fn l2_distance(left: &[f32], right: &[f32]) -> f32 {
    left.iter()
        .zip(right)
        .map(|(left, right)| {
            let delta = left - right;
            delta * delta
        })
        .sum()
}

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn index_partitions(rows: usize) -> u32 {
    let partitions = if rows <= SMALL_INDEX_ROWS {
        (rows / 512).clamp(1, 16)
    } else {
        // Roughly sqrt(rows): 1,000 partitions for 1M rows.
        (rows as f64).sqrt().round().clamp(16.0, 4_096.0) as usize
    };
    u32::try_from(partitions).expect("partition count is bounded")
}

fn parse_arguments(
    arguments: impl IntoIterator<Item = String>,
) -> Result<Option<Arguments>, Box<dyn std::error::Error>> {
    let mut output = None;
    let mut overwrite = false;
    let mut config = Config {
        rows: DEFAULT_ROWS,
        dimensions: DEFAULT_DIMENSIONS,
        batch_rows: DEFAULT_BATCH_ROWS,
        partitions: None,
    };
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--output" => {
                output = Some(PathBuf::from(
                    arguments.next().ok_or("--output needs a directory")?,
                ))
            }
            "--overwrite" => overwrite = true,
            "--rows" => {
                let value = arguments.next().ok_or("--rows needs a number")?;
                config.rows = value.parse()?;
            }
            "--dimensions" => {
                let value = arguments.next().ok_or("--dimensions needs a number")?;
                config.dimensions = value.parse()?;
            }
            "--batch-rows" => {
                let value = arguments.next().ok_or("--batch-rows needs a number")?;
                config.batch_rows = value.parse()?;
            }
            "--partitions" => {
                let value = arguments.next().ok_or("--partitions needs a number")?;
                config.partitions = Some(value.parse()?);
            }
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument {argument}").into()),
        }
    }
    let output = output.ok_or("--output is required")?;
    if output.as_os_str().is_empty() || output.parent().is_none() {
        return Err("--output must name a non-root disposable directory".into());
    }
    if !(MIN_ROWS..=MAX_ROWS).contains(&config.rows) {
        return Err(format!("--rows must be in {MIN_ROWS}..={MAX_ROWS}").into());
    }
    if !(MIN_DIMENSIONS..=MAX_DIMENSIONS).contains(&config.dimensions) {
        return Err(format!("--dimensions must be in {MIN_DIMENSIONS}..={MAX_DIMENSIONS}").into());
    }
    if !(MIN_BATCH_ROWS..=MAX_BATCH_ROWS).contains(&config.batch_rows) {
        return Err(format!("--batch-rows must be in {MIN_BATCH_ROWS}..={MAX_BATCH_ROWS}").into());
    }
    if config.partitions.is_some_and(|p| p == 0 || p > 4_096) {
        return Err("--partitions must be in 1..=4096".into());
    }
    Ok(Some(Arguments {
        output,
        overwrite,
        config,
    }))
}

fn usage() -> String {
    format!(
        "Usage: generate-index-demo --output <new-directory> [--overwrite] [--rows {MIN_ROWS}..={MAX_ROWS}] [--dimensions {MIN_DIMENSIONS}..={MAX_DIMENSIONS}] [--batch-rows {MIN_BATCH_ROWS}..={MAX_BATCH_ROWS}] [--partitions 1..=4096]\nDefaults: {DEFAULT_ROWS} rows, {DEFAULT_DIMENSIONS} dimensions, {DEFAULT_BATCH_ROWS}-row write batches, IVF_FLAT index, measured baseline and shifted searches.\nScale example: --rows 1000000 --dimensions 768 (streams writes; expect several GB on disk and a long index build)."
    )
}

fn prepare_output(output: &Path, overwrite: bool) -> Result<(), Box<dyn std::error::Error>> {
    if output.exists() {
        let metadata = fs::symlink_metadata(output)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err("--output must be a real directory, not a file or symlink".into());
        }
        if !overwrite {
            return Err("output already exists; choose a new directory or explicitly pass --overwrite for a prior index demo".into());
        }
        verify_marker(output)?;
        for name in ["items.lance", "manifest.json"] {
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

fn verify_marker(output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let marker = output.join("manifest.json");
    if !marker.is_file() {
        return Err("--overwrite requires this generator's manifest.json marker".into());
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

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    fs::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small() -> Config {
        Config {
            rows: MIN_ROWS,
            dimensions: MIN_DIMENSIONS,
            batch_rows: MIN_BATCH_ROWS,
            partitions: None,
        }
    }

    #[test]
    fn seeded_rows_are_reproducible_and_controlled() {
        let config = small();
        for index in 0..config.rows {
            let left = row(config, index);
            let right = row(config, index);
            assert_eq!(left.id, right.id);
            assert_eq!(left.vector, right.vector);
        }
        let baseline = measure(config, false);
        assert_eq!(baseline.zero_vector_ids, ["item-00000", "item-00001"]);
        assert!(
            baseline
                .duplicate_vectors
                .iter()
                .any(|group| group.item_ids == ["item-00002", "item-00003"])
        );
        assert_eq!(
            l2_distance(&row(config, 6).vector, &row(config, 7).vector),
            0.015625
        );
        assert_eq!(
            l2_distance(&row(config, 8).vector, &row(config, 9).vector),
            0.015625
        );
        let shifted = measure(config, true);
        assert_eq!(
            shifted.zero_vector_ids,
            ["item-00000", "item-00001", "item-00013"]
        );
        let shifted_row = |index| shifted_row(config, index);
        assert!(
            l2_distance(&shifted_row(8).vector, &shifted_row(10).vector)
                < l2_distance(&shifted_row(8).vector, &shifted_row(9).vector)
        );
    }

    #[test]
    fn selectivity_counts_are_complete() {
        let counts = measure(small(), false).selectivity;
        assert_eq!(counts.categories.values().sum::<usize>(), MIN_ROWS);
        assert_eq!(counts.regions.values().sum::<usize>(), MIN_ROWS);
        assert_eq!(counts.active.values().sum::<usize>(), MIN_ROWS);
        assert_eq!(counts.clusters.values().sum::<usize>(), MIN_ROWS);
        assert_eq!(counts.categories.get("anchor"), Some(&5));
    }

    #[test]
    fn streaming_reader_writes_every_row_in_bounded_batches() {
        let config = Config {
            rows: 1_000,
            dimensions: 768,
            batch_rows: 256,
            partitions: None,
        };
        let reader = streaming_reader(config).unwrap();
        let mut total = 0;
        let mut batches = 0;
        for batch in reader {
            let batch = batch.unwrap();
            assert!(batch.num_rows() <= config.batch_rows);
            total += batch.num_rows();
            batches += 1;
        }
        assert_eq!(total, 1_000);
        assert_eq!(batches, 4);
    }

    #[test]
    fn partition_rule_keeps_small_defaults_and_scales_up() {
        assert_eq!(index_partitions(256), 1);
        assert_eq!(index_partitions(DEFAULT_ROWS), 16);
        assert_eq!(index_partitions(100_000), 16);
        assert_eq!(index_partitions(1_000_000), 1_000);
    }

    #[test]
    fn arguments_are_explicit_and_bounded() {
        assert!(parse_arguments(Vec::<String>::new()).is_err());
        assert!(
            parse_arguments([
                "--output".to_owned(),
                "/tmp/demo".to_owned(),
                "--rows".to_owned(),
                "12".to_owned()
            ])
            .is_err()
        );
        assert!(
            parse_arguments([
                "--output".to_owned(),
                "/tmp/demo".to_owned(),
                "--dimensions".to_owned(),
                "2".to_owned()
            ])
            .is_err()
        );
        assert!(parse_arguments(["--output".to_owned(), "/".to_owned()]).is_err());
        let parsed = parse_arguments([
            "--output".to_owned(),
            "/tmp/demo".to_owned(),
            "--rows".to_owned(),
            "256".to_owned(),
            "--dimensions".to_owned(),
            "8".to_owned(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(parsed.config.rows, 256);
        assert_eq!(parsed.config.dimensions, 8);
        assert_eq!(parsed.config.batch_rows, DEFAULT_BATCH_ROWS);
        let scaled = parse_arguments(
            [
                "--output",
                "/tmp/demo",
                "--rows",
                "1000000",
                "--dimensions",
                "768",
                "--batch-rows",
                "4096",
            ]
            .map(str::to_owned),
        )
        .unwrap()
        .unwrap();
        assert_eq!(scaled.config.rows, 1_000_000);
        assert_eq!(scaled.config.dimensions, 768);
        assert_eq!(scaled.config.batch_rows, 4_096);
        assert!(
            parse_arguments(["--output", "/tmp/demo", "--rows", "1000001"].map(str::to_owned))
                .is_err()
        );
        assert!(
            parse_arguments(["--output", "/tmp/demo", "--batch-rows", "10"].map(str::to_owned))
                .is_err()
        );
    }

    #[test]
    fn overwrite_requires_the_matching_marker_and_preserves_unrelated_files() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("demo");
        fs::create_dir(&output).unwrap();
        assert!(prepare_output(&output, false).is_err());
        assert!(prepare_output(&output, true).is_err());
        fs::write(
            output.join("manifest.json"),
            br#"{"generator":"generate-media-demo"}"#,
        )
        .unwrap();
        assert!(prepare_output(&output, true).is_err());
        fs::write(
            output.join("manifest.json"),
            br#"{"generator":"generate-index-demo"}"#,
        )
        .unwrap();
        fs::write(output.join("items.lance"), b"old").unwrap();
        fs::write(output.join("keep.txt"), b"keep").unwrap();
        prepare_output(&output, true).unwrap();
        assert!(!output.join("items.lance").exists());
        assert_eq!(fs::read(output.join("keep.txt")).unwrap(), b"keep");
    }
}
