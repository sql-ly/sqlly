//! Backends for the analysis panels: Index Autopsy, Embedding Observatory,
//! Media Similarity Explorer, and index/table maintenance. Each panel takes
//! its own small trait so windowed tests stub only what that panel calls.
//! `NativeLabBackend` and `NativeCatalogBackend` serve all of them from one
//! local Lance or embedded LanceDB profile.

use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use sqlly_core::{ConnectionProfile, ResultColumn};
use sqlly_lance::ddl::{
    ApprovedCatalogAction, CatalogIntent, CatalogPreview, CatalogReceipt, IndexBuildSpec,
};
use sqlly_lance::{
    CancellationToken, DataType, DistanceMetric, IndexList, LanceAdapter, SchemaMetadata,
    SqlRequest, SqlTable,
};
use sqlly_retrieval::{CorpusEmbeddingRef, Modality};
use sqlly_services::embedding_lab::{
    BatchRepairPlan, EmbeddingLabError, EmbeddingObservatoryRun, EmbeddingProfileRequest,
    ObservatoryOptions, RepairPredicatePreview, RetrievalDriftReport, RetrievalDriftRequest,
};
use sqlly_services::index_lab::{
    self as index_lab, CandidateBuildRequest, CandidateComparison, CandidateCostPreview,
    FragmentStatistics, IndexLabError, IndexLabGeneration, IndexLabReport, IndexLabRequest,
    VectorDistributionEstimate, VectorDistributionRequest,
};
use sqlly_services::index_lab_queries::{
    IndexLabQueryError, IndexLabQueryRequest, PreparedIndexLab,
};
use sqlly_services::media_lab::{
    self, MediaGalleryReport, MediaGalleryRequest, MediaLabError, MediaSimilarityReport,
    MultimodalEncoder, MultimodalSearchReport, MultimodalSearchRequest, TemporalMediaItem,
    TemporalMediaRequest,
};

use super::backend::TableRows;
use super::management_backend::{
    ManagementError, ManagementResult, cached_writable_adapter, open_read_adapter,
};
use super::retrieval_backend::{quote_identifier, quote_literal, retrieval_model};
use super::view_model::SearchVectorColumn;

const RECORD_LOOKUP_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq)]
pub struct LabSchema {
    pub resolved_version: u64,
    pub columns: Vec<ResultColumn>,
    pub vector_columns: Vec<SearchVectorColumn>,
    pub id_columns: Vec<String>,
    pub text_columns: Vec<String>,
    pub binary_columns: Vec<String>,
    pub scalar_columns: Vec<String>,
}

impl LabSchema {
    pub fn from_metadata(metadata: &SchemaMetadata) -> Self {
        let mut id_columns = Vec::new();
        let mut text_columns = Vec::new();
        let mut binary_columns = Vec::new();
        let mut scalar_columns = Vec::new();
        let mut columns = Vec::new();
        let vector_columns = metadata
            .vector_column_descriptors()
            .into_iter()
            .filter(|descriptor| descriptor.dimensions > 0)
            .map(|descriptor| SearchVectorColumn {
                path: descriptor.path,
                dimensions: descriptor.dimensions,
            })
            .collect();
        for field in metadata.arrow_schema.fields() {
            columns.push(sqlly_engines::lance::arrow::result_column(field));
            let name = field.name().clone();
            match field.data_type() {
                DataType::Binary | DataType::LargeBinary => binary_columns.push(name),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
                    id_columns.push(name.clone());
                    text_columns.push(name.clone());
                    scalar_columns.push(name);
                }
                DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64 => {
                    id_columns.push(name.clone());
                    scalar_columns.push(name);
                }
                DataType::Boolean | DataType::Float32 | DataType::Float64 => {
                    scalar_columns.push(name);
                }
                _ => {}
            }
        }
        Self {
            resolved_version: metadata.resolved_version,
            columns,
            vector_columns,
            id_columns,
            text_columns,
            binary_columns,
            scalar_columns,
        }
    }

    pub fn column(&self, name: &str) -> Option<&ResultColumn> {
        self.columns.iter().find(|column| column.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordLookup {
    pub table: String,
    pub version: Option<u64>,
    pub id_column: String,
    pub ids: Vec<String>,
}

impl RecordLookup {
    pub fn new(
        table: impl Into<String>,
        version: Option<u64>,
        id_column: impl Into<String>,
    ) -> Self {
        Self {
            table: table.into(),
            version,
            id_column: id_column.into(),
            ids: Vec::new(),
        }
    }

    pub fn with_ids(mut self, ids: Vec<String>) -> Self {
        self.ids = ids;
        self
    }

    fn sql(&self) -> Option<(String, SqlTable)> {
        let unique: Vec<&String> = {
            let mut seen = HashSet::new();
            self.ids
                .iter()
                .filter(|id| !id.trim().is_empty() && seen.insert(id.as_str()))
                .take(RECORD_LOOKUP_LIMIT)
                .collect()
        };
        if unique.is_empty() {
            return None;
        }
        let literals = unique
            .iter()
            .map(|id| quote_literal(id))
            .collect::<Vec<_>>()
            .join(", ");
        let alias = "__sqlly_record_lookup";
        let sql = format!(
            "SELECT * FROM {} WHERE CAST({} AS VARCHAR) IN ({}) LIMIT {}",
            quote_identifier(alias),
            quote_identifier(&self.id_column),
            literals,
            unique.len()
        );
        Some((
            sql,
            SqlTable {
                table: self.table.clone(),
                alias: Some(alias.into()),
                version: self.version,
            },
        ))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaSimilarityRequest {
    pub anchor_id: String,
    pub vector_column: String,
    pub id_column: String,
    pub metric: DistanceMetric,
    pub top_k: usize,
    pub filter: Option<String>,
    pub near_duplicate_threshold: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexCandidate {
    pub column: String,
    pub name: Option<String>,
    pub spec: IndexBuildSpec,
}

impl IndexCandidate {
    pub fn intent(&self, table: &str) -> CatalogIntent {
        CatalogIntent::CreateIndex {
            table: table.to_owned(),
            column: self.column.clone(),
            name: self.name.clone(),
            spec: self.spec.clone(),
        }
    }
}

#[async_trait::async_trait]
pub trait IndexLabBackend: Send + Sync + 'static {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema>;

    async fn indexes(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexList>;

    async fn prepare(
        &self,
        request: IndexLabQueryRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<PreparedIndexLab>;

    async fn run(
        &self,
        request: IndexLabRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexLabReport>;

    async fn records(
        &self,
        request: RecordLookup,
        cancellation: CancellationToken,
    ) -> ManagementResult<TableRows>;

    /// Measures the copy cost of a candidate comparison without building
    /// anything; the comparison itself repeats this check.
    async fn preview_candidates(
        &self,
        request: CandidateBuildRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<CandidateCostPreview>;

    /// Builds each candidate index on its own copy inside the request's
    /// workspace and benchmarks it there. The source dataset is fingerprinted
    /// before and after and never written.
    async fn compare_candidates(
        &self,
        request: CandidateBuildRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<CandidateComparison>;

    async fn fragments(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<FragmentStatistics>;

    async fn estimate_distribution(
        &self,
        request: VectorDistributionRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<VectorDistributionEstimate>;
}

#[allow(clippy::too_many_arguments)]
#[async_trait::async_trait]
pub trait ObservatoryBackend: Send + Sync + 'static {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema>;

    async fn versions(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<u64>>;

    /// Profiles the column with the optional extras (projection, component
    /// distributions, neighbour density, validation rules).
    async fn observe(
        &self,
        request: EmbeddingProfileRequest,
        options: ObservatoryOptions,
        cancellation: CancellationToken,
    ) -> ManagementResult<EmbeddingObservatoryRun>;

    /// Projects a query vector onto a 2D PCA map and compares Exact vs ANN
    /// top-K neighbors. Read-only.
    async fn query_overlay(
        &self,
        _table: String,
        _version: Option<u64>,
        _vector_column: String,
        _id_column: Option<String>,
        _metric: sqlly_lance::DistanceMetric,
        _query_vector: Vec<f32>,
        _k: usize,
        _projection: sqlly_services::embedding_lab::PcaProjection2d,
        _cancellation: CancellationToken,
    ) -> ManagementResult<sqlly_services::embedding_lab::QueryOverlayResult> {
        Err(ManagementError::Unsupported(
            "query overlay is not supported by this backend".to_string(),
        ))
    }

    /// Neighborhood-agreement drift signal between two versions or columns,
    /// plus an optional judged suite on both sides. Read-only.
    async fn retrieval_drift(
        &self,
        request: RetrievalDriftRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<RetrievalDriftReport>;

    /// Counts what a repair plan's predicate matches at its pinned version.
    /// Read-only.
    async fn preview_repair(
        &self,
        plan: BatchRepairPlan,
        cancellation: CancellationToken,
    ) -> ManagementResult<RepairPredicatePreview>;

    async fn records(
        &self,
        request: RecordLookup,
        cancellation: CancellationToken,
    ) -> ManagementResult<TableRows>;
}

#[async_trait::async_trait]
pub trait MediaExplorerBackend: Send + Sync + 'static {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema>;

    async fn gallery(
        &self,
        request: MediaGalleryRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<MediaGalleryReport>;

    async fn similar(
        &self,
        request: MediaSimilarityRequest,
        gallery: &MediaGalleryReport,
        cancellation: CancellationToken,
    ) -> ManagementResult<MediaSimilarityReport>;

    /// The model the corpus vectors declare in their column metadata. A
    /// column without metadata gets an unverified space no encoder matches.
    async fn corpus_embedding(
        &self,
        table: &str,
        version: Option<u64>,
        vector_column: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<CorpusEmbeddingRef>;

    /// Text or image search through `encoder`; refused unless the encoder
    /// declares the corpus embedding space.
    async fn search_with_model(
        &self,
        request: MultimodalSearchRequest,
        encoder: Arc<dyn MultimodalEncoder>,
        cancellation: CancellationToken,
    ) -> ManagementResult<MultimodalSearchReport>;

    /// Segment and duration values from real columns only.
    async fn temporal(
        &self,
        request: TemporalMediaRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<TemporalMediaItem>>;
}

#[async_trait::async_trait]
pub trait CatalogBackend: Send + Sync + 'static {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema>;

    async fn indexes(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexList>;

    async fn preview(
        &self,
        intent: CatalogIntent,
        cancellation: CancellationToken,
    ) -> ManagementResult<CatalogPreview>;

    async fn commit(
        &self,
        approval: ApprovedCatalogAction,
        cancellation: CancellationToken,
    ) -> ManagementResult<CatalogReceipt>;
}

pub type SharedIndexLabBackend = Arc<dyn IndexLabBackend>;
pub type SharedObservatoryBackend = Arc<dyn ObservatoryBackend>;
pub type SharedMediaExplorerBackend = Arc<dyn MediaExplorerBackend>;
pub type SharedCatalogBackend = Arc<dyn CatalogBackend>;

pub struct NativeLabBackend {
    adapter: LanceAdapter,
}

impl NativeLabBackend {
    pub async fn open(profile: &ConnectionProfile) -> ManagementResult<Self> {
        let adapter = open_read_adapter(profile, &CancellationToken::new()).await?;
        Ok(Self { adapter })
    }

    async fn records(
        adapter: &LanceAdapter,
        request: RecordLookup,
        cancellation: CancellationToken,
    ) -> ManagementResult<TableRows> {
        let Some((sql, table)) = request.sql() else {
            return Ok(TableRows {
                columns: Vec::new(),
                rows: Vec::new(),
                resolved_version: request.version.unwrap_or(0),
            });
        };
        let result = adapter
            .execute_sql(SqlRequest::new(sql, vec![table]), cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        let resolved_version = request
            .version
            .or_else(|| {
                result
                    .provenance
                    .run
                    .tables
                    .first()
                    .map(|table| table.version)
            })
            .unwrap_or(0);
        let columns = result
            .schema
            .fields()
            .iter()
            .map(|field| sqlly_engines::lance::arrow::result_column(field))
            .collect::<Vec<_>>();
        let mut stream = result.stream;
        let mut rows = Vec::new();
        while let Some(batch) = stream.next().await {
            let batch = batch.map_err(ManagementError::from_lance)?;
            for row in 0..batch.num_rows() {
                rows.push(sqlly_engines::lance::arrow::row_values(&batch, row));
            }
        }
        Ok(TableRows {
            columns,
            rows,
            resolved_version,
        })
    }
}

fn index_lab_error(error: IndexLabError) -> ManagementError {
    match error {
        IndexLabError::InvalidInput(message) => ManagementError::InvalidInput(message),
        IndexLabError::Resolve(source) => ManagementError::from_lance(source),
    }
}

fn index_lab_query_error(error: IndexLabQueryError) -> ManagementError {
    match error {
        IndexLabQueryError::InvalidInput(message) => ManagementError::InvalidInput(message),
        IndexLabQueryError::InvalidData(message) => ManagementError::failed(message),
        IndexLabQueryError::Lance(source) => ManagementError::from_lance(source),
        IndexLabQueryError::IndexLab(source) => index_lab_error(source),
    }
}

fn embedding_lab_error(error: EmbeddingLabError) -> ManagementError {
    match error {
        EmbeddingLabError::InvalidInput(message) => ManagementError::InvalidInput(message),
        EmbeddingLabError::Lance(source) => ManagementError::from_lance(source),
    }
}

fn media_lab_error(error: MediaLabError) -> ManagementError {
    match error {
        MediaLabError::InvalidInput(message) => ManagementError::InvalidInput(message),
        MediaLabError::Lance(source) => ManagementError::from_lance(source),
    }
}

#[async_trait::async_trait]
impl IndexLabBackend for NativeLabBackend {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema> {
        let metadata = self
            .adapter
            .schema(table, version, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        Ok(LabSchema::from_metadata(&metadata))
    }

    async fn indexes(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexList> {
        self.adapter
            .indexes(table, None, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn prepare(
        &self,
        request: IndexLabQueryRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<PreparedIndexLab> {
        sqlly_services::index_lab_queries::prepare_index_lab(&self.adapter, &request, cancellation)
            .await
            .map_err(index_lab_query_error)
    }

    async fn run(
        &self,
        request: IndexLabRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexLabReport> {
        let control = IndexLabGeneration::default().control(cancellation);
        sqlly_services::index_lab::run_index_lab(&self.adapter, &request, &control)
            .await
            .map_err(index_lab_error)
    }

    async fn records(
        &self,
        request: RecordLookup,
        cancellation: CancellationToken,
    ) -> ManagementResult<TableRows> {
        Self::records(&self.adapter, request, cancellation).await
    }

    async fn preview_candidates(
        &self,
        request: CandidateBuildRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<CandidateCostPreview> {
        index_lab::preview_candidate_cost(&self.adapter, &request, &cancellation)
            .await
            .map_err(index_lab_error)
    }

    async fn compare_candidates(
        &self,
        request: CandidateBuildRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<CandidateComparison> {
        crate::lance::management_backend::install_default_write_audit();
        let control = IndexLabGeneration::default().control(cancellation);
        index_lab::compare_candidate_indexes(&self.adapter, &request, &control)
            .await
            .map_err(index_lab_error)
    }

    async fn fragments(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<FragmentStatistics> {
        index_lab::fragment_statistics(&self.adapter, table, version, &cancellation)
            .await
            .map_err(index_lab_error)
    }

    async fn estimate_distribution(
        &self,
        request: VectorDistributionRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<VectorDistributionEstimate> {
        index_lab::estimate_vector_distribution(&self.adapter, &request, &cancellation)
            .await
            .map_err(index_lab_error)
    }
}

#[async_trait::async_trait]
impl ObservatoryBackend for NativeLabBackend {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema> {
        IndexLabBackend::schema(self, table, version, cancellation).await
    }

    async fn versions(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<u64>> {
        let versions = self
            .adapter
            .versions(table, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        Ok(versions
            .versions
            .iter()
            .map(|version| version.version)
            .collect())
    }

    async fn observe(
        &self,
        request: EmbeddingProfileRequest,
        options: ObservatoryOptions,
        cancellation: CancellationToken,
    ) -> ManagementResult<EmbeddingObservatoryRun> {
        sqlly_services::embedding_lab::run_embedding_observatory(
            &self.adapter,
            &request,
            &options,
            &cancellation,
        )
        .await
        .map_err(embedding_lab_error)
    }

    async fn query_overlay(
        &self,
        table: String,
        version: Option<u64>,
        vector_column: String,
        id_column: Option<String>,
        metric: sqlly_lance::DistanceMetric,
        query_vector: Vec<f32>,
        k: usize,
        projection: sqlly_services::embedding_lab::PcaProjection2d,
        cancellation: CancellationToken,
    ) -> ManagementResult<sqlly_services::embedding_lab::QueryOverlayResult> {
        sqlly_services::embedding_lab::compute_query_overlay(
            &self.adapter,
            &table,
            version,
            &vector_column,
            id_column.as_deref(),
            metric,
            &query_vector,
            k,
            &projection,
            &cancellation,
        )
        .await
        .map_err(embedding_lab_error)
    }

    async fn retrieval_drift(
        &self,
        request: RetrievalDriftRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<RetrievalDriftReport> {
        sqlly_services::embedding_lab::retrieval_drift(&self.adapter, &request, &cancellation)
            .await
            .map_err(embedding_lab_error)
    }

    async fn preview_repair(
        &self,
        plan: BatchRepairPlan,
        cancellation: CancellationToken,
    ) -> ManagementResult<RepairPredicatePreview> {
        sqlly_services::embedding_lab::preview_repair_predicate(&self.adapter, &plan, &cancellation)
            .await
            .map_err(embedding_lab_error)
    }

    async fn records(
        &self,
        request: RecordLookup,
        cancellation: CancellationToken,
    ) -> ManagementResult<TableRows> {
        Self::records(&self.adapter, request, cancellation).await
    }
}

#[async_trait::async_trait]
impl MediaExplorerBackend for NativeLabBackend {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema> {
        IndexLabBackend::schema(self, table, version, cancellation).await
    }

    async fn gallery(
        &self,
        request: MediaGalleryRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<MediaGalleryReport> {
        media_lab::inspect_media_gallery(&self.adapter, &request, &cancellation)
            .await
            .map_err(media_lab_error)
    }

    async fn similar(
        &self,
        request: MediaSimilarityRequest,
        gallery: &MediaGalleryReport,
        cancellation: CancellationToken,
    ) -> ManagementResult<MediaSimilarityReport> {
        media_lab::find_similar_media_items(
            &self.adapter,
            gallery,
            &request.anchor_id,
            &request.vector_column,
            &request.id_column,
            request.metric,
            request.top_k,
            request.filter.clone(),
            request.near_duplicate_threshold,
            &cancellation,
        )
        .await
        .map_err(media_lab_error)
    }

    async fn corpus_embedding(
        &self,
        table: &str,
        version: Option<u64>,
        vector_column: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<CorpusEmbeddingRef> {
        let metadata = self
            .adapter
            .schema(table, version, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        media_corpus_embedding(&metadata, vector_column)
    }

    async fn search_with_model(
        &self,
        request: MultimodalSearchRequest,
        encoder: Arc<dyn MultimodalEncoder>,
        cancellation: CancellationToken,
    ) -> ManagementResult<MultimodalSearchReport> {
        media_lab::search_media_with_model(&self.adapter, encoder.as_ref(), &request, &cancellation)
            .await
            .map_err(media_lab_error)
    }

    async fn temporal(
        &self,
        request: TemporalMediaRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<TemporalMediaItem>> {
        media_lab::temporal_media_metadata(&self.adapter, &request, &cancellation)
            .await
            .map_err(media_lab_error)
    }
}

/// The corpus declaration for a media vector column. Modality comes from
/// `embedding.modality` when the column records it; a gallery column without
/// it is taken to hold image vectors. The space stays unverified unless the
/// metadata names one, so no encoder matches an undeclared corpus.
pub fn media_corpus_embedding(
    metadata: &SchemaMetadata,
    vector_column: &str,
) -> ManagementResult<CorpusEmbeddingRef> {
    let mut model =
        retrieval_model(metadata, vector_column).map_err(|error| match error.deferred {
            Some(message) => ManagementError::detected_message(
                super::management_backend::DetectedClass::Unsupported,
                message,
            ),
            None => ManagementError::unsupported(error.message),
        })?;
    let declared = metadata
        .vector_candidates
        .iter()
        .find(|candidate| candidate.path == vector_column)
        .and_then(|candidate| candidate.metadata.get("embedding.modality"))
        .map(|value| value.trim().to_ascii_lowercase());
    model.modality = match declared.as_deref() {
        Some("text") => Modality::Text,
        Some("audio") => Modality::Audio,
        Some("multimodal") => Modality::Multimodal,
        _ => Modality::Image,
    };
    let fingerprint = format!(
        "{}:{}:{vector_column}",
        metadata.table, metadata.resolved_version
    );
    Ok(CorpusEmbeddingRef::new(model, fingerprint))
}

/// Index and table catalog actions. The writable adapter is opened once and
/// kept, because a preview and its commit must share the adapter's
/// one-time preview store.
pub struct NativeCatalogBackend {
    profile: ConnectionProfile,
    adapter: tokio::sync::Mutex<Option<LanceAdapter>>,
}

impl NativeCatalogBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self {
            profile,
            adapter: tokio::sync::Mutex::new(None),
        }
    }

    async fn writable(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        cached_writable_adapter(&self.adapter, &self.profile, cancellation).await
    }
}

#[async_trait::async_trait]
impl CatalogBackend for NativeCatalogBackend {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema> {
        let adapter = open_read_adapter(&self.profile, &cancellation).await?;
        let metadata = adapter
            .schema(table, version, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        Ok(LabSchema::from_metadata(&metadata))
    }

    async fn indexes(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexList> {
        let adapter = open_read_adapter(&self.profile, &cancellation).await?;
        adapter
            .indexes(table, None, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn preview(
        &self,
        intent: CatalogIntent,
        cancellation: CancellationToken,
    ) -> ManagementResult<CatalogPreview> {
        let adapter = self.writable(&cancellation).await?;
        adapter
            .preview_catalog_action(intent, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn commit(
        &self,
        approval: ApprovedCatalogAction,
        cancellation: CancellationToken,
    ) -> ManagementResult<CatalogReceipt> {
        let adapter = self.writable(&cancellation).await?;
        adapter
            .commit_catalog_action(approval, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use sqlly_lance::{Field, Schema, VectorColumn};

    use super::*;

    fn metadata(column_metadata: HashMap<String, String>) -> SchemaMetadata {
        let element = Arc::new(Field::new("item", DataType::Float32, true));
        SchemaMetadata {
            table: "products".into(),
            resolved_version: 4,
            arrow_schema: Arc::new(Schema::new(vec![Field::new(
                "vector",
                DataType::FixedSizeList(element, 4),
                true,
            )])),
            vector_candidates: vec![VectorColumn {
                path: "vector".into(),
                dimensions: 4,
                element_type: DataType::Float32,
                nullable: true,
                metadata: column_metadata,
            }],
        }
    }

    #[test]
    fn media_corpus_defaults_to_an_unverified_image_space() {
        let corpus = media_corpus_embedding(&metadata(HashMap::new()), "vector").unwrap();
        assert_eq!(corpus.model.modality, Modality::Image);
        assert_eq!(corpus.dimensions, 4);
        assert!(corpus.embedding_space.as_str().starts_with("unverified:"));
        assert!(media_corpus_embedding(&metadata(HashMap::new()), "missing").is_err());
    }

    #[test]
    fn media_corpus_reads_the_declared_space_and_modality() {
        let declared = HashMap::from([
            ("embedding.space".to_owned(), "clip-vit-b32".to_owned()),
            ("embedding.modality".to_owned(), "Multimodal".to_owned()),
            ("embedding.model".to_owned(), "clip".to_owned()),
        ]);
        let corpus = media_corpus_embedding(&metadata(declared), "vector").unwrap();
        assert_eq!(corpus.embedding_space.as_str(), "clip-vit-b32");
        assert_eq!(corpus.model.modality, Modality::Multimodal);
        assert_eq!(corpus.corpus_fingerprint, "products:4:vector");
    }
}
