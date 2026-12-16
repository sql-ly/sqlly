//! Lineage columns, hashes and the destination table contract. Every chunk
//! row carries its source id, the source content hash, the chunking config
//! hash, the source timestamp, the embedding model and revision, and the run
//! that wrote it. `lineage_key` folds the parts that decide whether a stored
//! chunk is still current, so diffing a rerun is a set comparison per source.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, FixedSizeListArray, Float32Array, Int64Array, RecordBatch, StringArray,
};
use futures::TryStreamExt;
use sqlly_lance::{
    CancellationToken, ColumnSpec, ColumnTypeSpec, Field, LanceAdapter, ScanRequest, SchemaRef,
    build_arrow_schema,
};

use super::IngestionError;
use super::chunking::Chunk;
use super::source::SourceRecord;

pub const LINEAGE_SCAN_PAGE: usize = 10_000;

pub fn sha256_hex(bytes: &[u8]) -> String {
    crate::lance_util::sha256_hex(bytes)
}

/// Identity of the embedding model as recorded per chunk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelLineage {
    pub provider: String,
    pub model_id: String,
    pub revision: String,
    pub dimensions: usize,
}

impl ModelLineage {
    /// The provider ID the embedding runtime reports for this model
    /// (`ollama:<model>`, `mlx:<model>`), which is what a query embedder must
    /// match before a typed question is compared with the stored vectors.
    pub fn provider_id(&self) -> String {
        match self.provider.as_str() {
            "fixture" => super::embed::FIXTURE_PROVIDER_ID.to_owned(),
            provider => format!("{provider}:{}", self.model_id),
        }
    }

    /// Arrow field metadata written on the vector column so search tools
    /// know which model produced the stored vectors.
    pub fn vector_field_metadata(&self) -> BTreeMap<String, String> {
        let provider = self.provider_id();
        BTreeMap::from([
            ("embedding.provider".to_owned(), provider.clone()),
            ("embedding.model".to_owned(), self.model_id.clone()),
            ("embedding.revision".to_owned(), self.revision.clone()),
            (
                "embedding.dimensions".to_owned(),
                self.dimensions.to_string(),
            ),
            (
                "embedding.space".to_owned(),
                format!("{provider}@{}/{}", self.revision, self.dimensions),
            ),
        ])
    }
}

pub fn lineage_key(
    source_id: &str,
    content_hash: &str,
    chunking_config_hash: &str,
    model: &ModelLineage,
) -> String {
    sha256_hex(
        format!(
            "{source_id}\u{1f}{content_hash}\u{1f}{chunking_config_hash}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            model.provider, model.model_id, model.revision, model.dimensions
        )
        .as_bytes(),
    )
}

/// Destination schema. Column order is part of the contract documented in
/// `docs/lance-ingestion-pipeline.md`.
pub fn chunk_columns(model: &ModelLineage) -> Vec<ColumnSpec> {
    let text = |name: &str, nullable| ColumnSpec::new(name, ColumnTypeSpec::Utf8, nullable);
    let int = |name: &str, nullable| ColumnSpec::new(name, ColumnTypeSpec::Int64, nullable);
    vec![
        text("chunk_id", false),
        text("source_id", false),
        int("chunk_ordinal", false),
        text("text", false),
        int("token_estimate", false),
        int("start_offset", false),
        int("end_offset", false),
        text("section", true),
        text("metadata_json", false),
        text("content_hash", false),
        text("chunking_config_hash", false),
        text("source_timestamp", true),
        text("embedding_provider", false),
        text("embedding_model", false),
        text("embedding_revision", false),
        text("pipeline_run_id", false),
        text("lineage_key", false),
        ColumnSpec::new(
            "vector",
            ColumnTypeSpec::FixedFloat32Vector {
                dimensions: model.dimensions,
            },
            false,
        )
        .with_metadata(model.vector_field_metadata()),
    ]
}

pub fn chunk_schema(model: &ModelLineage) -> Result<SchemaRef, IngestionError> {
    Ok(build_arrow_schema(&chunk_columns(model))?)
}

/// One embedded chunk ready to write.
#[derive(Debug, Clone)]
pub struct ChunkRow<'a> {
    pub record: &'a SourceRecord,
    pub chunk: Chunk,
    pub vector: Vec<f32>,
    pub lineage_key: String,
}

pub fn build_batch(
    schema: &SchemaRef,
    rows: &[ChunkRow<'_>],
    chunking_config_hash: &str,
    model: &ModelLineage,
    run_id: &str,
) -> Result<RecordBatch, IngestionError> {
    let ints = |values: Vec<i64>| Arc::new(Int64Array::from(values)) as ArrayRef;
    let repeat = |value: &str| {
        Arc::new(StringArray::from_iter_values(std::iter::repeat_n(
            value,
            rows.len(),
        ))) as ArrayRef
    };
    let mut flat = Vec::with_capacity(rows.len() * model.dimensions);
    for row in rows {
        if row.vector.len() != model.dimensions {
            return Err(IngestionError::Validation(format!(
                "vector for {} has {} dimensions, expected {}",
                row.record.source_id,
                row.vector.len(),
                model.dimensions
            )));
        }
        flat.extend_from_slice(&row.vector);
    }
    let item = match schema.field_with_name("vector").map(Field::data_type) {
        Ok(sqlly_lance::DataType::FixedSizeList(item, _)) => item.clone(),
        _ => {
            return Err(IngestionError::Validation(
                "schema has no vector column".into(),
            ));
        }
    };
    let vectors = FixedSizeListArray::try_new(
        item,
        i32::try_from(model.dimensions)
            .map_err(|_| IngestionError::Validation("dimensions overflow".into()))?,
        Arc::new(Float32Array::from(flat)),
        None,
    )
    .map_err(|error| IngestionError::Validation(error.to_string()))?;

    // Serialize `record.metadata` once per distinct `SourceRecord` instead of
    // once per chunk.
    let mut metadata_cache: std::collections::HashMap<usize, String> =
        std::collections::HashMap::new();
    let mut metadata_keys: Vec<usize> = Vec::with_capacity(rows.len());
    for row in rows {
        let ptr = (row.record as *const SourceRecord) as usize;
        metadata_cache.entry(ptr).or_insert_with(|| {
            serde_json::to_string(&row.record.metadata).expect("metadata serializes")
        });
        metadata_keys.push(ptr);
    }
    let metadata_array = Arc::new(StringArray::from_iter_values(
        metadata_keys.iter().map(|ptr| metadata_cache[ptr].as_str()),
    )) as ArrayRef;

    let columns: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(
            rows.iter()
                .map(|r| format!("{}#{}", r.record.source_id, r.chunk.ordinal)),
        )) as ArrayRef,
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|r| r.record.source_id.as_str()),
        )) as ArrayRef,
        ints(rows.iter().map(|r| r.chunk.ordinal as i64).collect()),
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|r| r.chunk.text.as_str()),
        )) as ArrayRef,
        ints(rows.iter().map(|r| r.chunk.token_estimate as i64).collect()),
        ints(rows.iter().map(|r| r.chunk.start as i64).collect()),
        ints(rows.iter().map(|r| r.chunk.end as i64).collect()),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.chunk.section.as_deref()),
        )) as ArrayRef,
        metadata_array,
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|r| r.record.content_hash.as_str()),
        )) as ArrayRef,
        repeat(chunking_config_hash),
        Arc::new(StringArray::from_iter(
            rows.iter().map(|r| r.record.source_timestamp.as_deref()),
        )) as ArrayRef,
        repeat(&model.provider),
        repeat(&model.model_id),
        repeat(&model.revision),
        repeat(run_id),
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|r| r.lineage_key.as_str()),
        )) as ArrayRef,
        Arc::new(vectors),
    ];
    RecordBatch::try_new(schema.clone(), columns)
        .map_err(|error| IngestionError::Validation(error.to_string()))
}

/// What the destination already holds: per source, row counts per lineage key.
#[derive(Debug, Clone, Default)]
pub struct DestinationState {
    pub by_source: BTreeMap<String, BTreeMap<String, u64>>,
    pub version: Option<u64>,
    pub rows: u64,
}

impl DestinationState {
    pub fn source_ids(&self) -> BTreeSet<&str> {
        self.by_source.keys().map(String::as_str).collect()
    }
}

/// Page through `source_id` and `lineage_key` only; vectors and text are
/// never read back, so memory stays proportional to the row count.
pub async fn scan_destination(
    adapter: &LanceAdapter,
    table: &str,
    cancel: &CancellationToken,
) -> Result<DestinationState, IngestionError> {
    let mut state = DestinationState::default();
    let mut offset = 0usize;
    loop {
        let mut request = ScanRequest::new(table);
        request.version = state.version;
        request.projection = vec!["source_id".into(), "lineage_key".into()];
        request.limit = LINEAGE_SCAN_PAGE;
        request.offset = offset;
        let result = adapter.scan(request, cancel.clone()).await?;
        if state.version.is_none() {
            state.version = result.provenance.tables.first().map(|table| table.version);
        }
        let batches: Vec<RecordBatch> = result.stream.try_collect().await?;
        let mut page_rows = 0usize;
        for batch in &batches {
            let sources = string_column(batch, "source_id")?;
            let keys = string_column(batch, "lineage_key")?;
            for row in 0..batch.num_rows() {
                let source = sources.value(row);
                let key = keys.value(row);
                if let Some(inner) = state.by_source.get_mut(source) {
                    if let Some(count) = inner.get_mut(key) {
                        *count += 1;
                    } else {
                        inner.insert(key.to_owned(), 1);
                    }
                } else {
                    let mut inner = BTreeMap::new();
                    inner.insert(key.to_owned(), 1);
                    state.by_source.insert(source.to_owned(), inner);
                }
            }
            page_rows += batch.num_rows();
        }
        state.rows += page_rows as u64;
        if page_rows < LINEAGE_SCAN_PAGE {
            return Ok(state);
        }
        offset += page_rows;
    }
}

pub(crate) fn string_column<'a>(
    batch: &'a RecordBatch,
    name: &str,
) -> Result<&'a StringArray, IngestionError> {
    batch
        .column_by_name(name)
        .and_then(|column| column.as_any().downcast_ref::<StringArray>())
        .ok_or_else(|| {
            IngestionError::Validation(format!("column `{name}` is missing or not Utf8"))
        })
}

/// Whether `table` exists in an embedded database, paging the listing.
pub async fn table_exists(
    adapter: &LanceAdapter,
    table: &str,
    cancel: &CancellationToken,
) -> Result<bool, IngestionError> {
    let mut request = sqlly_lance::TablePageRequest::default();
    loop {
        let page = adapter.list_tables(request.clone(), cancel).await?;
        if page.tables.iter().any(|info| info.name == table) {
            return Ok(true);
        }
        match page.next_cursor {
            Some(cursor) => request.start_after = Some(cursor),
            None => return Ok(false),
        }
    }
}

/// SQL string literal for Lance predicates.
pub fn quote_literal(value: &str) -> String {
    crate::lance_util::sql_quote_literal(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lineage_key_changes_with_each_part() {
        let model = ModelLineage {
            provider: "fixture".into(),
            model_id: "m".into(),
            revision: "1".into(),
            dimensions: 8,
        };
        let base = lineage_key("a", "c", "k", &model);
        assert_eq!(base, lineage_key("a", "c", "k", &model));
        assert_ne!(base, lineage_key("b", "c", "k", &model));
        assert_ne!(base, lineage_key("a", "d", "k", &model));
        assert_ne!(base, lineage_key("a", "c", "l", &model));
        let revised = ModelLineage {
            revision: "2".into(),
            ..model.clone()
        };
        assert_ne!(base, lineage_key("a", "c", "k", &revised));
    }

    #[test]
    fn batch_matches_declared_schema() {
        let record = SourceRecord {
            source_id: "T-1".into(),
            text: "hello".into(),
            metadata: Default::default(),
            source_timestamp: None,
            content_hash: "h".into(),
        };
        let model = ModelLineage {
            provider: "fixture".into(),
            model_id: "m".into(),
            revision: "1".into(),
            dimensions: 3,
        };
        let schema = chunk_schema(&model).unwrap();
        let rows = vec![ChunkRow {
            record: &record,
            chunk: Chunk {
                ordinal: 0,
                text: "hello".into(),
                start: 0,
                end: 5,
                section: None,
                token_estimate: 1,
            },
            vector: vec![1.0, 0.0, 0.0],
            lineage_key: "lk".into(),
        }];
        let batch = build_batch(&schema, &rows, "cfg", &model, "run").unwrap();
        assert_eq!(batch.num_rows(), 1);
        assert_eq!(batch.schema(), schema);
        let mut bad = rows.clone();
        bad[0].vector.pop();
        assert!(build_batch(&schema, &bad, "cfg", &model, "run").is_err());
        assert_eq!(quote_literal("it's"), "'it''s'");
    }
}
