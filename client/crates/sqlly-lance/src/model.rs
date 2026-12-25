use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;

use arrow_schema::{DataType, SchemaRef};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::BatchStream;

pub const DEFAULT_SCAN_LIMIT: usize = 1_000;
pub const MAX_SCAN_LIMIT: usize = 1_000_000;
pub const DEFAULT_SEARCH_K: usize = 10;
pub const MAX_SEARCH_K: usize = 10_000;
pub const DEFAULT_TABLE_PAGE_SIZE: u32 = 100;
pub const MAX_TABLE_PAGE_SIZE: u32 = 1_000;
pub const MAX_SQL_BYTES: usize = 1024 * 1024;
pub const MAX_SQL_TABLES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    RawLance,
    EmbeddedLanceDb,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RawLance => f.write_str("raw Lance"),
            Self::EmbeddedLanceDb => f.write_str("embedded LanceDB"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionKind {
    Auto,
    RawLance,
    EmbeddedLanceDb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
    ReadOnly,
    TableDiscovery,
    SchemaMetadata,
    BoundedScan,
    ExactSearch,
    ApproximateSearch,
    SqlSelect,
    Explain,
    IndexMetadata,
    VersionMetadata,
    Mutations,
    CloudConnections,
    ModelInference,
    FullTextSearch,
    HybridSearch,
    Media,
    /// List tags and branches and open them read-only.
    VersionRefs,
    /// Create or delete tags and create or delete branches.
    RefManagement,
    /// Add, drop, rename, or cast columns.
    SchemaEvolution,
    /// Keyed upsert through the engine's merge-insert operation.
    MergeInsert,
    /// Rename a table inside a database.
    RenameTable,
    /// Refresh or retrain existing indices.
    IndexMaintenance,
    /// Remove retained versions that a cleanup policy selects.
    VersionCleanup,
    /// Copy one retained version to a separate, user-chosen location.
    DisposableCopy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Supported,
    Unsupported,
    Unknown,
    PermissionDenied,
    ServerManaged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub state: CapabilityState,
    pub reason: Option<String>,
}

impl Capability {
    fn supported() -> Self {
        Self {
            state: CapabilityState::Supported,
            reason: None,
        }
    }

    fn unsupported(reason: &str) -> Self {
        Self {
            state: CapabilityState::Unsupported,
            reason: Some(reason.to_owned()),
        }
    }

    fn permission_denied(reason: &str) -> Self {
        Self {
            state: CapabilityState::PermissionDenied,
            reason: Some(reason.to_owned()),
        }
    }

    pub(crate) fn with_state(state: CapabilityState, reason: Option<String>) -> Self {
        Self { state, reason }
    }
}

const WRITE_KINDS: [CapabilityKind; 6] = [
    CapabilityKind::RefManagement,
    CapabilityKind::SchemaEvolution,
    CapabilityKind::MergeInsert,
    CapabilityKind::IndexMaintenance,
    CapabilityKind::VersionCleanup,
    CapabilityKind::DisposableCopy,
];

const WRITES_NEED_OPT_IN: &str =
    "Open the table through the writable path with the profile's write opt-in.";

const RENAME_TABLE_UNSUPPORTED: &str = "LanceDB Embedded 0.42.1 rejects rename_table and raw Lance datasets have no table catalog; copy the table to a new name instead";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub backend: BackendKind,
    pub sdk: SdkVersions,
    entries: BTreeMap<CapabilityKind, Capability>,
}

impl Capabilities {
    pub(crate) fn local(backend: BackendKind) -> Self {
        let mut entries = BTreeMap::new();
        for kind in [
            CapabilityKind::ReadOnly,
            CapabilityKind::TableDiscovery,
            CapabilityKind::SchemaMetadata,
            CapabilityKind::BoundedScan,
            CapabilityKind::ExactSearch,
            CapabilityKind::ApproximateSearch,
            CapabilityKind::SqlSelect,
            CapabilityKind::Explain,
            CapabilityKind::IndexMetadata,
            CapabilityKind::VersionMetadata,
            CapabilityKind::FullTextSearch,
            CapabilityKind::HybridSearch,
            CapabilityKind::Media,
            CapabilityKind::VersionRefs,
        ] {
            entries.insert(kind, Capability::supported());
        }
        // Mutations are refused for the same reason as every write kind:
        // this handle is read-only until the profile opts in to writes. One
        // cause, one state, so a caller can group them as one refusal.
        for kind in std::iter::once(CapabilityKind::Mutations).chain(WRITE_KINDS) {
            entries.insert(kind, Capability::permission_denied(WRITES_NEED_OPT_IN));
        }
        entries.insert(
            CapabilityKind::RenameTable,
            Capability::unsupported(RENAME_TABLE_UNSUPPORTED),
        );
        entries.insert(
            CapabilityKind::CloudConnections,
            Capability::unsupported("only existing local filesystem paths are accepted"),
        );
        entries.insert(
            CapabilityKind::ModelInference,
            Capability::unsupported("only precomputed raw vectors are accepted"),
        );
        Self {
            backend,
            sdk: SdkVersions::pinned(backend),
            entries,
        }
    }

    pub(crate) fn local_writable(backend: BackendKind) -> Self {
        Self::local(backend).with_profile_writes()
    }

    /// These capabilities as the writable path reports them: what a profile's
    /// write opt-in turns on (mutations and the write kinds) becomes
    /// supported. A read-only adapter opened for a writable profile uses this
    /// to describe what the connection can do rather than what one read
    /// handle can.
    pub fn with_profile_writes(mut self) -> Self {
        for kind in WRITE_KINDS {
            if self.get(kind).map(|capability| capability.state)
                == Some(CapabilityState::PermissionDenied)
            {
                self.entries.insert(kind, Capability::supported());
            }
        }
        self.entries
            .insert(CapabilityKind::Mutations, Capability::supported());
        self
    }

    /// Rejects an operation unless `kind` is supported, preserving the recorded reason.
    pub(crate) fn require(
        &self,
        kind: CapabilityKind,
        operation: &'static str,
    ) -> crate::error::Result<()> {
        let capability = self.entries.get(&kind);
        match capability.map(|capability| capability.state) {
            Some(CapabilityState::Supported) => Ok(()),
            Some(CapabilityState::PermissionDenied) => {
                Err(crate::error::LanceError::MutationPermissionDenied { operation })
            }
            _ => Err(crate::error::LanceError::unsupported(
                operation,
                capability
                    .and_then(|capability| capability.reason.clone())
                    .unwrap_or_else(|| format!("{kind:?} is not available on this connection")),
            )),
        }
    }

    /// Rejects a read unless `kind` is supported, with an error typed by the recorded state:
    /// `PermissionDenied` and `ServerManaged` keep their meaning, while `Unsupported`,
    /// `Unknown` (unverified preview paths) and missing entries become `UnsupportedOperation`.
    /// Unlike [`Capabilities::require`], a denied read is never reported as the write opt-in.
    pub(crate) fn require_read(
        &self,
        kind: CapabilityKind,
        operation: &'static str,
    ) -> crate::error::Result<()> {
        use crate::error::LanceError;
        let capability = self.entries.get(&kind);
        let reason = || {
            capability
                .and_then(|capability| capability.reason.clone())
                .unwrap_or_else(|| format!("{kind:?} is not available on this connection"))
        };
        match capability.map(|capability| capability.state) {
            Some(CapabilityState::Supported) => Ok(()),
            Some(CapabilityState::PermissionDenied) => Err(LanceError::PermissionDenied {
                operation,
                reason: reason(),
            }),
            Some(CapabilityState::ServerManaged) => Err(LanceError::ServerManaged {
                operation,
                reason: reason(),
            }),
            Some(CapabilityState::Unknown) => Err(LanceError::unsupported(
                operation,
                format!("not verified on this connection: {}", reason()),
            )),
            Some(CapabilityState::Unsupported) | None => {
                Err(LanceError::unsupported(operation, reason()))
            }
        }
    }

    pub fn get(&self, kind: CapabilityKind) -> Option<&Capability> {
        self.entries.get(&kind)
    }

    pub(crate) fn set(&mut self, kind: CapabilityKind, capability: Capability) {
        self.entries.insert(kind, capability);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&CapabilityKind, &Capability)> {
        self.entries.iter()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdkVersions {
    pub arrow: String,
    pub datafusion: String,
    pub lance: String,
    pub lancedb: Option<String>,
}

impl SdkVersions {
    fn pinned(backend: BackendKind) -> Self {
        Self {
            arrow: "59.3.3".to_owned(),
            datafusion: "55.3.0".to_owned(),
            lance: "15.0.0".to_owned(),
            lancedb: match backend {
                BackendKind::RawLance => None,
                BackendKind::EmbeddedLanceDb => Some("0.42.1".to_owned()),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableInfo {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TablePageRequest {
    pub limit: u32,
    pub start_after: Option<String>,
}

impl Default for TablePageRequest {
    fn default() -> Self {
        Self {
            limit: DEFAULT_TABLE_PAGE_SIZE,
            start_after: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TablePage {
    pub tables: Vec<TableInfo>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorColumnKind {
    Float16,
    Float32,
    Float64,
    Binary,
    MultiVector,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorColumn {
    pub path: String,
    pub dimensions: usize,
    pub element_type: DataType,
    pub nullable: bool,
    pub metadata: HashMap<String, String>,
}

impl VectorColumn {
    pub fn is_binary(&self) -> bool {
        self.element_type == DataType::UInt8
    }

    /// Bit dimension for binary (`UInt8`) vector columns (`dimensions * 8`).
    pub fn bit_dimensions(&self) -> Option<usize> {
        self.is_binary()
            .then_some(self.dimensions.saturating_mul(8))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MultiVectorColumn {
    pub path: String,
    pub dimensions: usize,
    pub element_type: DataType,
    pub is_large_list: bool,
    pub nullable: bool,
    pub metadata: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorColumnDescriptor {
    pub path: String,
    pub kind: VectorColumnKind,
    /// Element count per vector (for `Binary`, this is byte length).
    pub dimensions: usize,
    /// Bit dimension for `Binary` columns (`dimensions * 8`); `None` for float vectors.
    pub bit_dimensions: Option<usize>,
    pub element_type: DataType,
    pub is_large_list: bool,
    pub nullable: bool,
    pub metadata: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SchemaMetadata {
    pub table: String,
    pub resolved_version: u64,
    pub arrow_schema: SchemaRef,
    pub vector_candidates: Vec<VectorColumn>,
}

impl SchemaMetadata {
    /// Discovers multi-vector columns (`List<FixedSizeList<Float16|Float32|Float64>>` and
    /// `LargeList<FixedSizeList<Float16|Float32|Float64>>`), including inside nested structs.
    pub fn multi_vector_candidates(&self) -> Vec<MultiVectorColumn> {
        let mut out = Vec::new();
        for field in self.arrow_schema.fields() {
            collect_multi_vector_candidates(field, field.name().clone(), &mut out);
        }
        out
    }

    /// Full typed descriptors for every single-vector (`Float16`, `Float32`, `Float64`,
    /// `Binary`/`UInt8`) and multi-vector (`List`/`LargeList` of fixed-size float vectors) column.
    pub fn vector_column_descriptors(&self) -> Vec<VectorColumnDescriptor> {
        let mut out = Vec::new();
        for field in self.arrow_schema.fields() {
            collect_vector_descriptors(field, field.name().clone(), &mut out);
        }
        out
    }
}

fn collect_multi_vector_candidates(
    field: &arrow_schema::FieldRef,
    path: String,
    out: &mut Vec<MultiVectorColumn>,
) {
    match field.data_type() {
        DataType::List(inner) | DataType::LargeList(inner) => {
            let is_large_list = matches!(field.data_type(), DataType::LargeList(_));
            if let DataType::FixedSizeList(element, dimensions) = inner.data_type()
                && matches!(
                    element.data_type(),
                    DataType::Float16 | DataType::Float32 | DataType::Float64
                )
                && let Ok(dimensions) = usize::try_from(*dimensions)
            {
                out.push(MultiVectorColumn {
                    path,
                    dimensions,
                    element_type: element.data_type().clone(),
                    is_large_list,
                    nullable: field.is_nullable(),
                    metadata: field.metadata().clone(),
                });
            }
        }
        DataType::Struct(children) => {
            for child in children {
                collect_multi_vector_candidates(child, format!("{path}.{}", child.name()), out);
            }
        }
        _ => {}
    }
}

fn collect_vector_descriptors(
    field: &arrow_schema::FieldRef,
    path: String,
    out: &mut Vec<VectorColumnDescriptor>,
) {
    match field.data_type() {
        DataType::FixedSizeList(element, dimensions) => {
            let kind = match element.data_type() {
                DataType::Float16 => Some(VectorColumnKind::Float16),
                DataType::Float32 => Some(VectorColumnKind::Float32),
                DataType::Float64 => Some(VectorColumnKind::Float64),
                DataType::UInt8 => Some(VectorColumnKind::Binary),
                _ => None,
            };
            if let (Some(kind), Ok(dimensions)) = (kind, usize::try_from(*dimensions)) {
                out.push(VectorColumnDescriptor {
                    path,
                    kind,
                    dimensions,
                    bit_dimensions: (kind == VectorColumnKind::Binary)
                        .then_some(dimensions.saturating_mul(8)),
                    element_type: element.data_type().clone(),
                    is_large_list: false,
                    nullable: field.is_nullable(),
                    metadata: field.metadata().clone(),
                });
            }
        }
        DataType::List(inner) | DataType::LargeList(inner) => {
            let is_large_list = matches!(field.data_type(), DataType::LargeList(_));
            if let DataType::FixedSizeList(element, dimensions) = inner.data_type()
                && matches!(
                    element.data_type(),
                    DataType::Float16 | DataType::Float32 | DataType::Float64
                )
                && let Ok(dimensions) = usize::try_from(*dimensions)
            {
                out.push(VectorColumnDescriptor {
                    path,
                    kind: VectorColumnKind::MultiVector,
                    dimensions,
                    bit_dimensions: None,
                    element_type: element.data_type().clone(),
                    is_large_list,
                    nullable: field.is_nullable(),
                    metadata: field.metadata().clone(),
                });
            }
        }
        DataType::Struct(children) => {
            for child in children {
                collect_vector_descriptors(child, format!("{path}.{}", child.name()), out);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexMetadata {
    pub id: Option<String>,
    pub name: String,
    pub index_type: String,
    pub type_url: Option<String>,
    pub columns: Vec<String>,
    pub field_ids: Option<Vec<i32>>,
    pub dataset_versions: Option<Vec<u64>>,
    pub index_versions: Option<Vec<i32>>,
    pub created_at: Option<DateTime<Utc>>,
    pub indexed_rows: Option<u64>,
    pub unindexed_rows: Option<u64>,
    pub size_bytes: Option<u64>,
    pub segment_count: Option<u32>,
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexList {
    pub table: String,
    pub resolved_version: u64,
    pub indices: Vec<IndexMetadata>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionMetadata {
    pub version: u64,
    pub timestamp: DateTime<Utc>,
    pub metadata: BTreeMap<String, String>,
    pub manifest_size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionList {
    pub table: String,
    pub resolved_version: u64,
    pub versions: Vec<VersionMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanRequest {
    pub table: String,
    pub version: Option<u64>,
    pub projection: Vec<String>,
    pub limit: usize,
    pub offset: usize,
}

impl ScanRequest {
    pub fn new(table: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            version: None,
            projection: Vec::new(),
            limit: DEFAULT_SCAN_LIMIT,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    Exact,
    Approximate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistanceMetric {
    L2,
    Cosine,
    Dot,
    Hamming,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchRequest {
    pub table: String,
    pub version: Option<u64>,
    pub vector_column: String,
    pub vector: Vec<f32>,
    /// Optional Float64 query vector for full-precision searches on Float64 columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_f64: Option<Vec<f64>>,
    /// Optional packed binary query vector for `FixedSizeList<UInt8>` / Hamming searches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_vector: Option<Vec<u8>>,
    /// Optional 2D query matrix for multi-vector (ColBERT / MaxSim) searches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_vector: Option<Vec<Vec<f32>>>,
    pub k: usize,
    pub mode: SearchMode,
    pub metric: DistanceMetric,
    pub projection: Vec<String>,
    pub filter: Option<String>,
    pub prefilter: bool,
    #[serde(default)]
    pub nprobes: Option<u32>,
    #[serde(default)]
    pub refine_factor: Option<u32>,
    /// HNSW search expansion factor (`ef`). Only valid for approximate search.
    #[serde(default)]
    pub ef: Option<u32>,
    /// Optional `(lower_bound, upper_bound)` distance range filter.
    #[serde(default)]
    pub distance_range: Option<(Option<f32>, Option<f32>)>,
    /// Skip unindexed rows during approximate search for lower latency.
    #[serde(default)]
    pub fast_search: bool,
}

impl SearchRequest {
    pub fn new(
        table: impl Into<String>,
        vector_column: impl Into<String>,
        vector: Vec<f32>,
    ) -> Self {
        Self {
            table: table.into(),
            version: None,
            vector_column: vector_column.into(),
            vector,
            vector_f64: None,
            binary_vector: None,
            multi_vector: None,
            k: DEFAULT_SEARCH_K,
            mode: SearchMode::Exact,
            metric: DistanceMetric::L2,
            projection: Vec::new(),
            filter: None,
            prefilter: true,
            nprobes: None,
            refine_factor: None,
            ef: None,
            distance_range: None,
            fast_search: false,
        }
    }

    pub fn new_f64(
        table: impl Into<String>,
        vector_column: impl Into<String>,
        vector: Vec<f64>,
    ) -> Self {
        let mut req = Self::new(table, vector_column, Vec::new());
        req.vector_f64 = Some(vector);
        req
    }

    pub fn new_binary(
        table: impl Into<String>,
        vector_column: impl Into<String>,
        vector: Vec<u8>,
    ) -> Self {
        let mut req = Self::new(table, vector_column, Vec::new());
        req.binary_vector = Some(vector);
        req.metric = DistanceMetric::Hamming;
        req
    }

    pub fn new_multi_vector(
        table: impl Into<String>,
        vector_column: impl Into<String>,
        vectors: Vec<Vec<f32>>,
    ) -> Self {
        let mut req = Self::new(table, vector_column, Vec::new());
        req.multi_vector = Some(vectors);
        req.metric = DistanceMetric::Cosine;
        req
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlTable {
    pub table: String,
    pub alias: Option<String>,
    pub version: Option<u64>,
}

impl SqlTable {
    pub fn new(table: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            alias: None,
            version: None,
        }
    }

    pub fn registration_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.table)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlRequest {
    pub sql: String,
    pub tables: Vec<SqlTable>,
}

impl SqlRequest {
    pub fn new(sql: impl Into<String>, tables: Vec<SqlTable>) -> Self {
        Self {
            sql: sql.into(),
            tables,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTable {
    pub table: String,
    pub registration_name: String,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunProvenance {
    pub backend: BackendKind,
    pub sdk: SdkVersions,
    pub tables: Vec<ResolvedTable>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchExecution {
    Exact,
    Ann,
    FullText,
    HybridRrf,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreKind {
    NativeDistance,
    NativeBm25,
    DerivedRrf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreSemantics {
    pub column: String,
    pub kind: ScoreKind,
    pub metric: DistanceMetric,
    pub smaller_is_better: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterSemantics {
    NotRequested,
    Prefilter,
    Postfilter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchProvenance {
    pub run: RunProvenance,
    pub execution: SearchExecution,
    pub execution_plan: Option<String>,
    pub score: ScoreSemantics,
    pub filter: FilterSemantics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SqlOperation {
    Query,
    Explain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlProvenance {
    pub run: RunProvenance,
    pub operation: SqlOperation,
}

pub struct QueryResult<P> {
    pub schema: SchemaRef,
    pub provenance: P,
    pub stream: BatchStream,
}

impl<P: fmt::Debug> fmt::Debug for QueryResult<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueryResult")
            .field("schema", &self.schema)
            .field("provenance", &self.provenance)
            .field("stream", &self.stream)
            .finish()
    }
}

pub type ScanResult = QueryResult<RunProvenance>;
pub type SearchResult = QueryResult<SearchProvenance>;
pub type SqlResult = QueryResult<SqlProvenance>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionInfo {
    pub backend: BackendKind,
    /// The local directory, or the normalized URI for cloud connections.
    pub path: PathBuf,
    /// Object-store or managed LanceDB details; `None` for local paths.
    pub remote: Option<crate::remote::RemoteConnectionInfo>,
}

/// What [`crate::LanceAdapter::explain`] plans. Each variant carries the same request the
/// matching execution method takes, so the plan describes exactly that call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "request")]
pub enum ExplainTarget {
    Scan(ScanRequest),
    /// Exact or ANN vector search, chosen by the request's `mode`.
    Search(SearchRequest),
    /// One SELECT query (not an `EXPLAIN` statement); DataFusion plans it.
    Sql(SqlRequest),
}

/// `Plan` never executes the query. `Analyze` runs it to collect runtime metrics and is
/// only accepted when explicitly requested and the target's read capability is supported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplainMode {
    #[default]
    Plan,
    Analyze,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplainRequest {
    pub target: ExplainTarget,
    pub mode: ExplainMode,
    /// Ask the engine for its verbose plan form. Ignored by `Analyze` on Lance/LanceDB,
    /// whose SDKs have no verbose analyze.
    pub verbose: bool,
}

impl ExplainRequest {
    /// A plan-only request: the query is never executed.
    pub fn plan(target: ExplainTarget) -> Self {
        Self {
            target,
            mode: ExplainMode::Plan,
            verbose: false,
        }
    }

    /// An explicit `EXPLAIN ANALYZE`: the query runs once to collect metrics.
    pub fn analyze(target: ExplainTarget) -> Self {
        Self {
            target,
            mode: ExplainMode::Analyze,
            verbose: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplainTargetKind {
    Scan,
    ExactSearch,
    ApproximateSearch,
    Sql,
}

/// Which API produced the plan text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSource {
    /// `lance::dataset::scanner::Scanner::{explain_plan, analyze_plan}`.
    LanceScanner,
    /// `lancedb::query::ExecutableQuery::{explain_plan, analyze_plan}`.
    LanceDbQuery,
    /// DataFusion `DataFrame::explain(verbose, analyze)`.
    DataFusion,
}

/// One plan block exactly as the engine printed it, e.g. DataFusion's `logical_plan` and
/// `physical_plan` rows, or the single physical plan Lance/LanceDB return.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSection {
    pub plan_type: String,
    pub plan: String,
}

/// Plan evidence as the engine reported it. `raw_plan` is never rewritten or summarized;
/// `analyze` is true only when the query actually ran to produce runtime metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanEvidence {
    pub target: ExplainTargetKind,
    pub source: PlanSource,
    pub analyze: bool,
    pub verbose: bool,
    pub sections: Vec<PlanSection>,
    /// The sections joined in engine order, each headed by its plan type.
    pub raw_plan: String,
    pub run: RunProvenance,
    pub captured_at: DateTime<Utc>,
}

/// Extract a float vector column (`FixedSizeList<Float16 | Float32 | Float64>`) from a
/// `RecordBatch` into `f64` vectors per row (`None` for null rows).
pub fn extract_float_vectors(
    batch: &arrow_array::RecordBatch,
    column: &str,
) -> crate::error::Result<Vec<Option<Vec<f64>>>> {
    let array = lookup_batch_column(batch, column)?;
    extract_float_vectors_from_array(array.as_ref(), column)
}

/// Extract a binary vector column (`FixedSizeList<UInt8>`) from a `RecordBatch` into
/// byte vectors per row (`None` for null rows).
pub fn extract_binary_vectors(
    batch: &arrow_array::RecordBatch,
    column: &str,
) -> crate::error::Result<Vec<Option<Vec<u8>>>> {
    use arrow_array::{Array, FixedSizeListArray, UInt8Array};
    let array = lookup_batch_column(batch, column)?;
    let fsl = array
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .ok_or_else(|| {
            crate::error::LanceError::unsupported(
                "extract binary vectors",
                format!("column `{column}` is not a FixedSizeList<UInt8>"),
            )
        })?;
    let dim = usize::try_from(fsl.value_length()).map_err(|_| {
        crate::error::LanceError::invalid_input("column", "negative fixed-size list length")
    })?;
    let values = fsl
        .values()
        .as_any()
        .downcast_ref::<UInt8Array>()
        .ok_or_else(|| {
            crate::error::LanceError::unsupported(
                "extract binary vectors",
                format!("column `{column}` element type is not UInt8"),
            )
        })?;
    let base_offset = fsl.offset();
    let mut rows = Vec::with_capacity(fsl.len());
    for row in 0..fsl.len() {
        if fsl.is_null(row) {
            rows.push(None);
            continue;
        }
        let start = (base_offset + row) * dim;
        let end = start + dim;
        rows.push(Some(values.values()[start..end].to_vec()));
    }
    Ok(rows)
}

/// Extract a multi-vector column (`List<FixedSizeList<Float16 | Float32 | Float64>>` or
/// `LargeList<FixedSizeList<Float16 | Float32 | Float64>>`) from a `RecordBatch` into
/// 2D `f64` matrices per row (`None` for null rows).
pub fn extract_multi_vectors(
    batch: &arrow_array::RecordBatch,
    column: &str,
) -> crate::error::Result<Vec<Option<Vec<Vec<f64>>>>> {
    use arrow_array::{Array, LargeListArray, ListArray};
    let array = lookup_batch_column(batch, column)?;
    if let Some(list) = array.as_any().downcast_ref::<ListArray>() {
        let mut rows = Vec::with_capacity(list.len());
        for row in 0..list.len() {
            if list.is_null(row) {
                rows.push(None);
                continue;
            }
            let slice = list.value(row);
            let sub_vecs = extract_float_vectors_from_array(slice.as_ref(), column)?
                .into_iter()
                .flatten()
                .collect();
            rows.push(Some(sub_vecs));
        }
        return Ok(rows);
    }
    if let Some(list) = array.as_any().downcast_ref::<LargeListArray>() {
        let mut rows = Vec::with_capacity(list.len());
        for row in 0..list.len() {
            if list.is_null(row) {
                rows.push(None);
                continue;
            }
            let slice = list.value(row);
            let sub_vecs = extract_float_vectors_from_array(slice.as_ref(), column)?
                .into_iter()
                .flatten()
                .collect();
            rows.push(Some(sub_vecs));
        }
        return Ok(rows);
    }
    Err(crate::error::LanceError::unsupported(
        "extract multi-vectors",
        format!("column `{column}` is not a List or LargeList of FixedSizeList float vectors"),
    ))
}

fn lookup_batch_column(
    batch: &arrow_array::RecordBatch,
    path: &str,
) -> crate::error::Result<arrow_array::ArrayRef> {
    if let Some(col) = batch.column_by_name(path) {
        return Ok(col.clone());
    }
    let mut parts = path.split('.');
    let first = parts.next().unwrap_or("");
    let mut current = batch
        .column_by_name(first)
        .ok_or_else(|| crate::error::LanceError::UnknownColumn {
            table: String::new(),
            column: path.to_owned(),
        })?
        .clone();
    for segment in parts {
        let struct_arr = current
            .as_any()
            .downcast_ref::<arrow_array::StructArray>()
            .ok_or_else(|| crate::error::LanceError::UnknownColumn {
                table: String::new(),
                column: path.to_owned(),
            })?;
        current = struct_arr
            .column_by_name(segment)
            .ok_or_else(|| crate::error::LanceError::UnknownColumn {
                table: String::new(),
                column: path.to_owned(),
            })?
            .clone();
    }
    Ok(current)
}

fn extract_float_vectors_from_array(
    array: &dyn arrow_array::Array,
    column: &str,
) -> crate::error::Result<Vec<Option<Vec<f64>>>> {
    use arrow_array::{Array, FixedSizeListArray, Float16Array, Float32Array, Float64Array};
    let fsl = array
        .as_any()
        .downcast_ref::<FixedSizeListArray>()
        .ok_or_else(|| {
            crate::error::LanceError::unsupported(
                "extract float vectors",
                format!("column `{column}` is not a FixedSizeList float vector"),
            )
        })?;
    let dim = usize::try_from(fsl.value_length()).map_err(|_| {
        crate::error::LanceError::invalid_input("column", "negative fixed-size list length")
    })?;
    let values = fsl.values();
    let base_offset = fsl.offset();
    let mut rows = Vec::with_capacity(fsl.len());
    if let Some(arr) = values.as_any().downcast_ref::<Float32Array>() {
        for row in 0..fsl.len() {
            if fsl.is_null(row) {
                rows.push(None);
                continue;
            }
            let start = (base_offset + row) * dim;
            let vec = arr.values()[start..start + dim]
                .iter()
                .map(|&v| f64::from(v))
                .collect();
            rows.push(Some(vec));
        }
        return Ok(rows);
    }
    if let Some(arr) = values.as_any().downcast_ref::<Float64Array>() {
        for row in 0..fsl.len() {
            if fsl.is_null(row) {
                rows.push(None);
                continue;
            }
            let start = (base_offset + row) * dim;
            rows.push(Some(arr.values()[start..start + dim].to_vec()));
        }
        return Ok(rows);
    }
    if let Some(arr) = values.as_any().downcast_ref::<Float16Array>() {
        for row in 0..fsl.len() {
            if fsl.is_null(row) {
                rows.push(None);
                continue;
            }
            let start = (base_offset + row) * dim;
            let vec = arr.values()[start..start + dim]
                .iter()
                .map(|&v| v.to_f64())
                .collect();
            rows.push(Some(vec));
        }
        return Ok(rows);
    }
    Err(crate::error::LanceError::unsupported(
        "extract float vectors",
        format!(
            "column `{column}` element type {} is not Float16, Float32, or Float64",
            values.data_type()
        ),
    ))
}

#[cfg(test)]
mod profile_write_tests {
    use super::*;

    #[test]
    fn profile_writes_turn_on_the_write_kinds_and_nothing_else() {
        let read = Capabilities::local(BackendKind::EmbeddedLanceDb);
        let written = read.clone().with_profile_writes();
        assert_eq!(
            written,
            Capabilities::local_writable(BackendKind::EmbeddedLanceDb)
        );
        for kind in WRITE_KINDS {
            assert_eq!(
                written.get(kind).map(|capability| capability.state),
                Some(CapabilityState::Supported)
            );
        }
        // Engine limits stay as they were.
        assert_eq!(
            written
                .get(CapabilityKind::RenameTable)
                .map(|capability| capability.state),
            Some(CapabilityState::Unsupported)
        );
        assert_eq!(
            written
                .get(CapabilityKind::CloudConnections)
                .map(|capability| capability.state),
            Some(CapabilityState::Unsupported)
        );
    }
}
