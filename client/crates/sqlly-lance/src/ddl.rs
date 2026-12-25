use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arrow_schema::{DataType, Field, Schema, TimeUnit};
use chrono::{DateTime, Utc};
use lancedb::DistanceType as LanceDbDistanceType;
use lancedb::index::Index;
use lancedb::index::scalar::{
    BTreeIndexBuilder, BitmapIndexBuilder, FtsIndexBuilder, LabelListIndexBuilder,
};
use lancedb::index::vector::{
    IvfFlatIndexBuilder, IvfHnswPqIndexBuilder, IvfHnswSqIndexBuilder, IvfPqIndexBuilder,
    IvfSqIndexBuilder,
};
use lancedb::table::OptimizeAction;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::adapter::{Inner, LanceAdapter, validate_table_name};
use crate::error::{LanceError, Result};
use crate::hashing::DigestWriter;
use crate::model::{BackendKind, CapabilityKind, CapabilityState, DistanceMetric, SchemaMetadata};
use crate::stream::cancellable;
#[path = "ddl_catalog.rs"]
mod catalog;
#[path = "ddl_export.rs"]
mod export;
pub(crate) use catalog::*;
pub use export::export_schema_code;

static NEXT_CATALOG_PREVIEW_ID: AtomicU64 = AtomicU64::new(1);
const MAX_CATALOG_COLUMNS: usize = 256;
const MAX_VECTOR_DIMENSIONS: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaExportFormat {
    ArrowText,
    JsonSchema,
    PythonLanceDb,
    RustLanceDb,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnTypeSpec {
    Utf8,
    Int64,
    Float64,
    Boolean,
    Binary,
    TimestampMicrosUtc,
    FixedFloat32Vector {
        dimensions: usize,
    },
    Int32,
    Float32,
    Date32,
    LargeUtf8,
    /// A fixed-size list of `dimensions` values of `element`. Items are
    /// nullable, matching `pa.list_(pa.float32(), N)` and the schema editor's
    /// `vector(N)` columns; [`Self::FixedFloat32Vector`] keeps required items.
    FixedVector {
        dimensions: usize,
        element: VectorElementType,
    },
}

/// The element types a fixed-size vector column may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorElementType {
    Float16,
    Float32,
    Float64,
    UInt8,
    Int8,
}

impl VectorElementType {
    pub const ALL: [Self; 5] = [
        Self::Float16,
        Self::Float32,
        Self::Float64,
        Self::UInt8,
        Self::Int8,
    ];

    pub fn to_arrow(self) -> DataType {
        match self {
            Self::Float16 => DataType::Float16,
            Self::Float32 => DataType::Float32,
            Self::Float64 => DataType::Float64,
            Self::UInt8 => DataType::UInt8,
            Self::Int8 => DataType::Int8,
        }
    }

    pub fn is_binary(self) -> bool {
        matches!(self, Self::UInt8)
    }
}

impl ColumnTypeSpec {
    /// Convenience constructor for a packed binary vector column (`FixedSizeList<UInt8, bytes>`),
    /// representing `bytes * 8` bits for Hamming distance search and indexing.
    pub fn fixed_binary_vector(bytes: usize) -> Self {
        Self::FixedVector {
            dimensions: bytes,
            element: VectorElementType::UInt8,
        }
    }
}

fn vector_width(dimensions: usize) -> Result<i32> {
    if dimensions == 0 || dimensions > MAX_VECTOR_DIMENSIONS {
        return Err(LanceError::invalid_input(
            "dimensions",
            format!("vector dimensions must be in 1..={MAX_VECTOR_DIMENSIONS}"),
        ));
    }
    i32::try_from(dimensions)
        .map_err(|_| LanceError::invalid_input("dimensions", "vector dimensions exceed i32"))
}

impl ColumnTypeSpec {
    pub fn to_arrow(&self) -> Result<DataType> {
        match self {
            Self::Utf8 => Ok(DataType::Utf8),
            Self::Int64 => Ok(DataType::Int64),
            Self::Float64 => Ok(DataType::Float64),
            Self::Boolean => Ok(DataType::Boolean),
            Self::Binary => Ok(DataType::Binary),
            Self::TimestampMicrosUtc => Ok(DataType::Timestamp(
                TimeUnit::Microsecond,
                Some("UTC".into()),
            )),
            Self::FixedFloat32Vector { dimensions } => {
                let width = vector_width(*dimensions)?;
                let item = Arc::new(Field::new("item", DataType::Float32, false));
                Ok(DataType::FixedSizeList(item, width))
            }
            Self::Int32 => Ok(DataType::Int32),
            Self::Float32 => Ok(DataType::Float32),
            Self::Date32 => Ok(DataType::Date32),
            Self::LargeUtf8 => Ok(DataType::LargeUtf8),
            Self::FixedVector {
                dimensions,
                element,
            } => {
                let width = vector_width(*dimensions)?;
                let item = Arc::new(Field::new("item", element.to_arrow(), true));
                Ok(DataType::FixedSizeList(item, width))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnSpec {
    pub name: String,
    pub data_type: ColumnTypeSpec,
    pub nullable: bool,
    /// Arrow field metadata written with the column. See
    /// [`validate_metadata`] for the limits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

impl ColumnSpec {
    pub fn new(name: impl Into<String>, data_type: ColumnTypeSpec, nullable: bool) -> Self {
        Self {
            name: name.into(),
            data_type,
            nullable,
            metadata: BTreeMap::new(),
        }
    }

    pub fn with_metadata(mut self, metadata: BTreeMap<String, String>) -> Self {
        self.metadata = metadata;
        self
    }
}

pub const MAX_METADATA_ENTRIES: usize = 64;
pub const MAX_METADATA_KEY_BYTES: usize = 256;
pub const MAX_METADATA_VALUE_BYTES: usize = 4_096;

/// Checks user-supplied field or table metadata before anything is written:
/// bounded entry count and sizes, no empty keys, no NUL bytes, and no keys
/// in the `lance` namespace the storage engine reads (encodings, blobs).
pub fn validate_metadata(scope: &'static str, metadata: &BTreeMap<String, String>) -> Result<()> {
    if metadata.len() > MAX_METADATA_ENTRIES {
        return Err(LanceError::invalid_input(
            scope,
            format!("no more than {MAX_METADATA_ENTRIES} metadata entries are allowed"),
        ));
    }
    for (key, value) in metadata {
        let trimmed = key.trim();
        if trimmed.is_empty() || trimmed != key {
            return Err(LanceError::invalid_input(
                scope,
                "metadata keys must be non-empty without surrounding spaces",
            ));
        }
        if key.len() > MAX_METADATA_KEY_BYTES || value.len() > MAX_METADATA_VALUE_BYTES {
            return Err(LanceError::invalid_input(
                scope,
                format!(
                    "metadata `{key}` exceeds {MAX_METADATA_KEY_BYTES} key bytes or {MAX_METADATA_VALUE_BYTES} value bytes"
                ),
            ));
        }
        if key.contains('\0') || value.contains('\0') {
            return Err(LanceError::invalid_input(
                scope,
                "metadata must not contain NUL bytes",
            ));
        }
        let lower_key = key.to_ascii_lowercase();
        if lower_key.starts_with("lance") && lower_key != "lance-encoding:blob" {
            return Err(LanceError::invalid_input(
                scope,
                format!("metadata key `{key}` is reserved for the storage engine"),
            ));
        }
    }
    Ok(())
}

fn default_pq_bits() -> u32 {
    8
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexBuildSpec {
    IvfFlat {
        num_partitions: u32,
        metric: DistanceMetric,
    },
    IvfPq {
        num_partitions: u32,
        num_sub_vectors: u32,
        #[serde(default = "default_pq_bits")]
        num_bits: u32,
        metric: DistanceMetric,
    },
    IvfSq {
        num_partitions: u32,
        metric: DistanceMetric,
    },
    IvfHnswSq {
        num_partitions: u32,
        m: u32,
        ef_construction: u32,
        metric: DistanceMetric,
    },
    IvfHnswPq {
        num_partitions: u32,
        num_sub_vectors: u32,
        m: u32,
        ef_construction: u32,
        metric: DistanceMetric,
    },
    BTree,
    Bitmap,
    LabelList,
    FullText,
    FullTextConfigured {
        with_position: bool,
        language: Option<String>,
        stem: bool,
        remove_stop_words: bool,
        ascii_folding: bool,
        base_tokenizer: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogIntent {
    CreateTable {
        table: String,
        columns: Vec<ColumnSpec>,
        /// Arrow schema metadata stored with the new table.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        table_metadata: BTreeMap<String, String>,
    },
    DropTable {
        table: String,
    },
    CreateIndex {
        table: String,
        column: String,
        name: Option<String>,
        spec: IndexBuildSpec,
    },
    DropIndex {
        table: String,
        index_name: String,
    },
    CompactTable {
        table: String,
    },
    /// Adds unindexed rows to existing indices (`retrain: false`) or retrains vector indices
    /// from current data (`retrain: true`). An empty `index_names` covers every index.
    OptimizeIndices {
        table: String,
        index_names: Vec<String>,
        retrain: bool,
    },
    /// Always rejected on local connections; see `CapabilityKind::RenameTable`.
    RenameTable {
        table: String,
        new_name: String,
    },
}

impl CatalogIntent {
    pub fn table(&self) -> &str {
        match self {
            Self::CreateTable { table, .. }
            | Self::DropTable { table }
            | Self::CreateIndex { table, .. }
            | Self::DropIndex { table, .. }
            | Self::CompactTable { table }
            | Self::OptimizeIndices { table, .. }
            | Self::RenameTable { table, .. } => table,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPreview {
    pub preview_id: u64,
    pub backend: BackendKind,
    pub table: String,
    pub observed_version: Option<u64>,
    pub operation_hash: String,
    pub summary: String,
    pub intent: CatalogIntent,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedCatalogAction {
    pub preview_id: u64,
    pub operation_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogReceipt {
    pub table: String,
    pub previous_version: Option<u64>,
    pub new_version: Option<u64>,
    pub operation_hash: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    pub committed_at: DateTime<Utc>,
}

#[derive(Default)]
pub(crate) struct CatalogPreviewStore {
    entries: Mutex<BTreeMap<u64, CatalogPreview>>,
}

impl CatalogPreviewStore {
    pub(crate) fn insert(&self, preview: CatalogPreview) {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard.len() >= 128 {
            if let Some(oldest) = guard.keys().next().copied() {
                guard.remove(&oldest);
            } else {
                break;
            }
        }
        guard.insert(preview.preview_id, preview);
    }

    pub(crate) fn consume(&self, approval: &ApprovedCatalogAction) -> Result<CatalogPreview> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(existing) = guard.get(&approval.preview_id) else {
            return Err(LanceError::InvalidApproval {
                reason: "catalog preview was not found or was already consumed".to_owned(),
            });
        };
        if existing.operation_hash != approval.operation_hash {
            return Err(LanceError::InvalidApproval {
                reason: "catalog operation hash does not match the issued preview".to_owned(),
            });
        }
        Ok(guard
            .remove(&approval.preview_id)
            .expect("verified catalog preview exists"))
    }
}

/// The Arrow schema for `columns` with no table metadata. At least one
/// column is required here; [`build_table_schema`] also accepts none.
pub fn build_arrow_schema(columns: &[ColumnSpec]) -> Result<Arc<Schema>> {
    if columns.is_empty() {
        return Err(LanceError::invalid_input(
            "columns",
            format!("column count must be in 1..={MAX_CATALOG_COLUMNS}"),
        ));
    }
    build_table_schema(columns, &BTreeMap::new())
}

/// The Arrow schema a `CreateTable` writes. An empty column list is an empty
/// schema, which embedded LanceDB (0.42) creates and reopens as a zero-column,
/// zero-row table; columns are added later through schema evolution.
pub fn build_table_schema(
    columns: &[ColumnSpec],
    table_metadata: &BTreeMap<String, String>,
) -> Result<Arc<Schema>> {
    if columns.len() > MAX_CATALOG_COLUMNS {
        return Err(LanceError::invalid_input(
            "columns",
            format!("column count must be in 0..={MAX_CATALOG_COLUMNS}"),
        ));
    }
    validate_metadata("table_metadata", table_metadata)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut fields = Vec::with_capacity(columns.len());
    for spec in columns {
        let trimmed = spec.name.trim();
        if trimmed.is_empty() {
            return Err(LanceError::invalid_input(
                "column",
                "column names must not be empty",
            ));
        }
        if !seen.insert(trimmed.to_owned()) {
            return Err(LanceError::invalid_input(
                "column",
                format!("duplicate column name `{trimmed}`"),
            ));
        }
        validate_metadata("column_metadata", &spec.metadata)?;
        let field = Field::new(trimmed, spec.data_type.to_arrow()?, spec.nullable);
        fields.push(if spec.metadata.is_empty() {
            field
        } else {
            field.with_metadata(spec.metadata.clone().into_iter().collect())
        });
    }
    Ok(Arc::new(Schema::new_with_metadata(
        fields,
        table_metadata.clone().into_iter().collect(),
    )))
}

fn catalog_operation_hash(
    backend: BackendKind,
    path: &std::path::Path,
    observed_version: Option<u64>,
    intent: &CatalogIntent,
) -> String {
    let mut sha = DigestWriter::new();
    sha.bytes(b"sqlly-lance-catalog-v1\0");
    sha.text(match backend {
        BackendKind::RawLance => "raw_lance",
        BackendKind::EmbeddedLanceDb => "embedded_lancedb",
    });
    sha.text(&path.to_string_lossy());
    sha.u64(observed_version.unwrap_or(0));
    match intent {
        CatalogIntent::CreateTable {
            table,
            columns,
            table_metadata,
        } => {
            sha.text("create_table");
            sha.text(table);
            sha.u64(columns.len() as u64);
            for col in columns {
                sha.text(&col.name);
                sha.text(&serde_json::to_string(&col.data_type).unwrap_or_default());
                sha.u64(u64::from(col.nullable));
                // Metadata joins the digest only when present, so tokens for
                // metadata-free tables are unchanged.
                if !col.metadata.is_empty() {
                    sha.text("column_metadata");
                    hash_metadata(&mut sha, &col.metadata);
                }
            }
            if !table_metadata.is_empty() {
                sha.text("table_metadata");
                hash_metadata(&mut sha, table_metadata);
            }
        }
        CatalogIntent::DropTable { table } => {
            sha.text("drop_table");
            sha.text(table);
        }
        CatalogIntent::CreateIndex {
            table,
            column,
            name,
            spec,
        } => {
            sha.text("create_index");
            sha.text(table);
            sha.text(column);
            sha.text(name.as_deref().unwrap_or(""));
            sha.text(&serde_json::to_string(spec).unwrap_or_default());
        }
        CatalogIntent::DropIndex { table, index_name } => {
            sha.text("drop_index");
            sha.text(table);
            sha.text(index_name);
        }
        CatalogIntent::CompactTable { table } => {
            sha.text("compact_table");
            sha.text(table);
        }
        CatalogIntent::OptimizeIndices {
            table,
            index_names,
            retrain,
        } => {
            sha.text("optimize_indices");
            sha.text(table);
            sha.u64(index_names.len() as u64);
            for name in index_names {
                sha.text(name);
            }
            sha.u64(u64::from(*retrain));
        }
        CatalogIntent::RenameTable { table, new_name } => {
            sha.text("rename_table");
            sha.text(table);
            sha.text(new_name);
        }
    }
    sha.hex()
}

fn hash_metadata(sha: &mut DigestWriter, metadata: &BTreeMap<String, String>) {
    sha.u64(metadata.len() as u64);
    for (key, value) in metadata {
        sha.text(key);
        sha.text(value);
    }
}

#[cfg(test)]
#[path = "ddl_tests.rs"]
mod tests;
