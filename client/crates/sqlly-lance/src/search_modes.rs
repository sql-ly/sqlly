use std::collections::HashMap;
use std::sync::Arc;

use arrow::compute::{concat_batches, interleave};
use arrow_array::{
    Array, ArrayRef, Float32Array, Float64Array, RecordBatch, UInt32Array, UInt64Array,
};
use arrow_schema::{DataType, Field, FieldRef, Schema as ArrowSchema, SchemaRef};
use futures::TryStreamExt;
use lance::io::RecordBatchStream as _;
use lance_index::scalar::FullTextSearchQuery;
use lancedb::Table;
use lancedb::query::{ExecutableQuery, QueryBase, Select};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::adapter::{LanceAdapter, ResolvedTable, validate_projection, validate_table_name};
use crate::error::{LanceError, Result};
use crate::model::*;
use crate::stream::{BatchStream, cancellable};

pub use sqlly_retrieval::DEFAULT_RRF_RANK_CONSTANT;
#[path = "search_modes_fusion.rs"]
mod fusion;
use fusion::*;
pub const RRF_SCORE_COLUMN: &str = "_relevance_score";
pub const VECTOR_RANK_COLUMN: &str = "_vector_rank";
pub const FTS_RANK_COLUMN: &str = "_fts_rank";
pub const VECTOR_SCORE_COLUMN: &str = "_vector_distance";
pub const FTS_SCORE_COLUMN: &str = "_fts_score";
const ROW_ID_COLUMN: &str = "_rowid";
const NATIVE_FTS_SCORE_COLUMN: &str = "_score";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullTextSearchRequest {
    pub table: String,
    pub version: Option<u64>,
    pub text_column: String,
    pub query: String,
    pub k: usize,
    pub projection: Vec<String>,
    pub filter: Option<String>,
    pub prefilter: bool,
}

impl FullTextSearchRequest {
    pub fn new(
        table: impl Into<String>,
        text_column: impl Into<String>,
        query: impl Into<String>,
    ) -> Self {
        Self {
            table: table.into(),
            version: None,
            text_column: text_column.into(),
            query: query.into(),
            k: DEFAULT_SEARCH_K,
            projection: Vec::new(),
            filter: None,
            prefilter: true,
        }
    }
}

/// Reciprocal rank fusion uses `1 / (rank_constant + rank)` with one-based ranks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReciprocalRankFusion {
    pub rank_constant: u32,
}

impl Default for ReciprocalRankFusion {
    fn default() -> Self {
        Self {
            rank_constant: DEFAULT_RRF_RANK_CONSTANT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridSearchRequest {
    pub vector: SearchRequest,
    pub text_column: String,
    pub query: String,
    pub rrf: ReciprocalRankFusion,
}

impl HybridSearchRequest {
    pub fn new(
        vector: SearchRequest,
        text_column: impl Into<String>,
        query: impl Into<String>,
    ) -> Self {
        Self {
            vector,
            text_column: text_column.into(),
            query: query.into(),
            rrf: ReciprocalRankFusion::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullTextIndexProvenance {
    pub name: String,
    pub index_type: String,
    pub column: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullTextScoreSemantics {
    pub column: String,
    pub kind: ScoreKind,
    pub smaller_is_better: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FullTextSearchProvenance {
    pub run: RunProvenance,
    pub execution: SearchExecution,
    pub execution_plan: Option<String>,
    pub score: FullTextScoreSemantics,
    pub filter: FilterSemantics,
    pub index: FullTextIndexProvenance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FusionMeasurement {
    IndependentlyMeasured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RrfFusionProvenance {
    pub rank_constant: u32,
    pub measurement: FusionMeasurement,
    pub score_column: String,
    pub vector_rank_column: String,
    pub full_text_rank_column: String,
    pub vector_score_column: String,
    pub full_text_score_column: String,
}

impl RrfFusionProvenance {
    fn new(rank_constant: u32) -> Self {
        Self {
            rank_constant,
            measurement: FusionMeasurement::IndependentlyMeasured,
            score_column: RRF_SCORE_COLUMN.to_owned(),
            vector_rank_column: VECTOR_RANK_COLUMN.to_owned(),
            full_text_rank_column: FTS_RANK_COLUMN.to_owned(),
            vector_score_column: VECTOR_SCORE_COLUMN.to_owned(),
            full_text_score_column: FTS_SCORE_COLUMN.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HybridComponentPlans {
    pub vector: Option<String>,
    pub full_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridSearchProvenance {
    pub run: RunProvenance,
    pub execution: SearchExecution,
    pub score: ScoreSemantics,
    pub filter: FilterSemantics,
    pub vector_execution: SearchExecution,
    pub component_plans: HybridComponentPlans,
    pub fusion: RrfFusionProvenance,
    pub full_text_index: FullTextIndexProvenance,
}

pub type FullTextSearchResult = QueryResult<FullTextSearchProvenance>;
pub type HybridSearchResult = QueryResult<HybridSearchProvenance>;

impl LanceAdapter {
    pub async fn search_full_text(
        &self,
        request: FullTextSearchRequest,
        cancellation: CancellationToken,
    ) -> Result<FullTextSearchResult> {
        self.search_full_text_impl(request, cancellation, false)
            .await
    }

    async fn search_full_text_impl(
        &self,
        request: FullTextSearchRequest,
        cancellation: CancellationToken,
        include_row_id: bool,
    ) -> Result<FullTextSearchResult> {
        validate_full_text_search(&request)?;
        self.capabilities
            .require_read(CapabilityKind::FullTextSearch, "full-text search")?;
        let resolved = self
            .resolve_table(&request.table, request.version, &cancellation)
            .await?;
        let schema = resolved_schema(&resolved, &cancellation).await?;
        validate_text_column(&schema, &request)?;
        let index = self
            .resolve_full_text_index(&resolved, &request, &cancellation)
            .await?;

        let execution_plan = if !self.can_explain() {
            None
        } else {
            match &resolved {
                ResolvedTable::Raw { dataset, .. } => {
                    let mut scanner = dataset.scan();
                    configure_raw_full_text(&mut scanner, &request, include_row_id)?;
                    Some(
                        cancellable(
                            async {
                                scanner
                                    .explain_plan(false)
                                    .await
                                    .map_err(LanceError::lance("explain full-text search"))
                            },
                            &cancellation,
                        )
                        .await?,
                    )
                }
                ResolvedTable::Embedded { table, .. } => {
                    let query = configure_embedded_full_text(table, &request, include_row_id)?;
                    match cancellable(
                        async {
                            query
                                .explain_plan(false)
                                .await
                                .map_err(LanceError::lancedb("explain full-text search"))
                        },
                        &cancellation,
                    )
                    .await
                    {
                        Ok(plan) => Some(plan),
                        Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
                        Err(_) if self.is_managed() => None,
                        Err(error) => return Err(error),
                    }
                }
            }
        };
        let provenance = FullTextSearchProvenance {
            run: self.run_provenance(&resolved, &request.table),
            execution: SearchExecution::FullText,
            execution_plan,
            score: FullTextScoreSemantics {
                column: NATIVE_FTS_SCORE_COLUMN.to_owned(),
                kind: ScoreKind::NativeBm25,
                smaller_is_better: false,
            },
            filter: filter_semantics(&request.filter, request.prefilter),
            index,
        };

        match resolved {
            ResolvedTable::Raw { dataset, .. } => {
                let mut scanner = dataset.scan();
                configure_raw_full_text(&mut scanner, &request, include_row_id)?;
                let stream = cancellable(
                    async {
                        scanner
                            .try_into_stream()
                            .await
                            .map_err(LanceError::lance("start full-text search"))
                    },
                    &cancellation,
                )
                .await?;
                let schema = stream.schema();
                validate_full_text_score(&schema, &request.table)?;
                let stream = stream.map_err(LanceError::lance("read full-text search batch"));
                Ok(FullTextSearchResult {
                    schema,
                    provenance,
                    stream: BatchStream::cancellable(stream, cancellation),
                })
            }
            ResolvedTable::Embedded { table, .. } => {
                let query = configure_embedded_full_text(&table, &request, include_row_id)?;
                let stream = cancellable(
                    async {
                        query
                            .execute()
                            .await
                            .map_err(LanceError::lancedb("start full-text search"))
                    },
                    &cancellation,
                )
                .await?;
                let schema = stream.schema();
                validate_full_text_score(&schema, &request.table)?;
                let stream = stream.map_err(LanceError::lancedb("read full-text search batch"));
                Ok(FullTextSearchResult {
                    schema,
                    provenance,
                    stream: BatchStream::cancellable(stream, cancellation),
                })
            }
        }
    }

    pub async fn search_hybrid(
        &self,
        mut request: HybridSearchRequest,
        cancellation: CancellationToken,
    ) -> Result<HybridSearchResult> {
        crate::adapter::validate_search(&request.vector)?;
        self.capabilities
            .require_read(CapabilityKind::HybridSearch, "hybrid search")?;
        let mut full_text_request = FullTextSearchRequest {
            table: request.vector.table.clone(),
            version: request.vector.version,
            text_column: request.text_column.clone(),
            query: request.query.clone(),
            k: request.vector.k,
            projection: request.vector.projection.clone(),
            filter: request.vector.filter.clone(),
            prefilter: request.vector.prefilter,
        };
        validate_full_text_search(&full_text_request)?;
        if request.rrf.rank_constant == 0 {
            return Err(LanceError::invalid_input(
                "rrf.rank_constant",
                "rank constant must be greater than zero",
            ));
        }

        let resolved = self
            .resolve_table(&request.vector.table, request.vector.version, &cancellation)
            .await?;
        let resolved_version = resolved.version();
        let schema = resolved_schema(&resolved, &cancellation).await?;
        validate_text_column(&schema, &full_text_request)?;
        let data_fields =
            hybrid_data_fields(&schema, &request.vector.projection, &request.vector.table)?;
        request.vector.version = Some(resolved_version);
        full_text_request.version = Some(resolved_version);

        let vector_request = request.vector.clone();
        let vector_cancel = cancellation.clone();
        let fts_cancel = cancellation.clone();
        let (
            (vector_provenance, vector_schema, vector_batches),
            (full_text_provenance, full_text_schema, full_text_batches),
        ) = tokio::try_join!(
            async {
                let result = self
                    .search_impl(vector_request, vector_cancel, true)
                    .await?;
                let provenance = result.provenance;
                let schema = result.schema;
                let batches = result.stream.try_collect::<Vec<_>>().await?;
                Ok::<_, LanceError>((provenance, schema, batches))
            },
            async {
                let result = self
                    .search_full_text_impl(full_text_request, fts_cancel, true)
                    .await?;
                let provenance = result.provenance;
                let schema = result.schema;
                let batches = result.stream.try_collect::<Vec<_>>().await?;
                Ok::<_, LanceError>((provenance, schema, batches))
            },
        )?;
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled);
        }

        let vector_batch = combine_batches(vector_schema, vector_batches)?;
        let full_text_batch = combine_batches(full_text_schema, full_text_batches)?;
        let fused = fuse_hybrid(
            &vector_batch,
            &full_text_batch,
            &data_fields,
            request.vector.k,
            request.rrf.rank_constant,
            &request.vector.table,
        )?;
        let provenance = HybridSearchProvenance {
            run: vector_provenance.run,
            execution: SearchExecution::HybridRrf,
            score: ScoreSemantics {
                column: RRF_SCORE_COLUMN.to_owned(),
                kind: ScoreKind::DerivedRrf,
                metric: request.vector.metric,
                smaller_is_better: false,
            },
            filter: vector_provenance.filter,
            vector_execution: vector_provenance.execution,
            component_plans: HybridComponentPlans {
                vector: vector_provenance.execution_plan,
                full_text: full_text_provenance.execution_plan,
            },
            fusion: RrfFusionProvenance::new(request.rrf.rank_constant),
            full_text_index: full_text_provenance.index,
        };
        let schema = fused.schema();
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled);
        }
        Ok(HybridSearchResult {
            schema,
            provenance,
            stream: BatchStream::cancellable(
                futures::stream::once(async move { Ok(fused) }),
                cancellation,
            ),
        })
    }

    async fn resolve_full_text_index(
        &self,
        resolved: &ResolvedTable,
        request: &FullTextSearchRequest,
        cancellation: &CancellationToken,
    ) -> Result<FullTextIndexProvenance> {
        let indices = self
            .indexes(&request.table, Some(resolved.version()), cancellation)
            .await?;
        indices
            .indices
            .into_iter()
            .find(|index| {
                index.columns.len() == 1
                    && index.columns[0] == request.text_column
                    && is_full_text_index(index)
            })
            .map(|index| FullTextIndexProvenance {
                name: index.name,
                index_type: index.index_type,
                column: request.text_column.clone(),
            })
            .ok_or_else(|| LanceError::MissingFullTextIndex {
                table: request.table.clone(),
                column: request.text_column.clone(),
                version: resolved.version(),
            })
    }
}

fn validate_full_text_search(request: &FullTextSearchRequest) -> Result<()> {
    validate_table_name(&request.table)?;
    if request.version == Some(0) {
        return Err(LanceError::invalid_input(
            "version",
            "dataset versions start at 1",
        ));
    }
    if request.text_column.is_empty() {
        return Err(LanceError::invalid_input(
            "text_column",
            "text column must not be empty",
        ));
    }
    if request.query.trim().is_empty() || request.query.len() > MAX_SQL_BYTES {
        return Err(LanceError::invalid_input(
            "query",
            "full-text query must be nonempty and within the query byte limit",
        ));
    }
    if request.k == 0 || request.k > MAX_SEARCH_K {
        return Err(LanceError::invalid_input(
            "k",
            format!("K must be in 1..={MAX_SEARCH_K}"),
        ));
    }
    if request
        .filter
        .as_ref()
        .is_some_and(|filter| filter.trim().is_empty() || filter.len() > MAX_SQL_BYTES)
    {
        return Err(LanceError::invalid_input(
            "filter",
            "filter must be nonempty and within the SQL byte limit",
        ));
    }
    validate_projection(&request.projection)
}

async fn resolved_schema(
    resolved: &ResolvedTable,
    cancellation: &CancellationToken,
) -> Result<SchemaRef> {
    match resolved {
        ResolvedTable::Raw { dataset, .. } => Ok(Arc::new(ArrowSchema::from(dataset.schema()))),
        ResolvedTable::Embedded { table, .. } => {
            cancellable(
                async {
                    table
                        .schema()
                        .await
                        .map_err(LanceError::lancedb("read full-text schema"))
                },
                cancellation,
            )
            .await
        }
    }
}

fn validate_text_column(schema: &ArrowSchema, request: &FullTextSearchRequest) -> Result<()> {
    let field =
        schema
            .field_with_name(&request.text_column)
            .map_err(|_| LanceError::UnknownColumn {
                table: request.table.clone(),
                column: request.text_column.clone(),
            })?;
    if !matches!(field.data_type(), DataType::Utf8 | DataType::LargeUtf8) {
        return Err(LanceError::unsupported(
            "full-text search",
            format!(
                "the selected column is not text: `{}` contains {}",
                request.text_column,
                field.data_type()
            ),
        ));
    }
    Ok(())
}

fn is_full_text_index(index: &IndexMetadata) -> bool {
    index.index_type.eq_ignore_ascii_case("fts")
        || index.index_type.eq_ignore_ascii_case("inverted")
        || index
            .type_url
            .as_deref()
            .is_some_and(|type_url| type_url.ends_with("InvertedIndexDetails"))
}

fn full_text_query(request: &FullTextSearchRequest) -> Result<FullTextSearchQuery> {
    FullTextSearchQuery::new(request.query.clone())
        .with_column(request.text_column.clone())
        .map(|query| query.limit(Some(request.k as i64)))
        .map_err(LanceError::lance("configure full-text query"))
}

fn configure_raw_full_text(
    scanner: &mut lance::dataset::scanner::Scanner,
    request: &FullTextSearchRequest,
    include_row_id: bool,
) -> Result<()> {
    scanner
        .full_text_search(full_text_query(request)?)
        .map_err(LanceError::lance("configure full-text search"))?;
    scanner.prefilter(request.prefilter);
    if let Some(filter) = &request.filter {
        scanner
            .filter(filter)
            .map_err(LanceError::lance("configure full-text filter"))?;
    }
    if !request.projection.is_empty() {
        scanner
            .project(&request.projection)
            .map_err(LanceError::lance("project full-text columns"))?;
    }
    if include_row_id {
        scanner.with_row_id();
    }
    scanner
        .limit(Some(request.k as i64), None)
        .map_err(LanceError::lance("bound full-text search"))?;
    Ok(())
}

fn configure_embedded_full_text(
    table: &Table,
    request: &FullTextSearchRequest,
    include_row_id: bool,
) -> Result<lancedb::query::Query> {
    let mut query = table
        .query()
        .full_text_search(full_text_query(request)?)
        .limit(request.k)
        .select(if request.projection.is_empty() {
            Select::All
        } else {
            Select::Columns(request.projection.clone())
        });
    if include_row_id {
        query = query.with_row_id();
    }
    if let Some(filter) = &request.filter {
        query = query.only_if(filter);
    }
    if !request.prefilter {
        query = query.postfilter();
    }
    Ok(query)
}

fn validate_full_text_score(schema: &ArrowSchema, table: &str) -> Result<()> {
    let field = schema
        .field_with_name(NATIVE_FTS_SCORE_COLUMN)
        .map_err(|_| LanceError::MetadataUnavailable {
            table: table.to_owned(),
            metadata: "full-text score",
            reason: "the engine result does not contain `_score`".to_owned(),
        })?;
    if field.data_type() != &DataType::Float32 {
        return Err(LanceError::MetadataUnavailable {
            table: table.to_owned(),
            metadata: "full-text score",
            reason: format!("expected Float32 `_score`, found {}", field.data_type()),
        });
    }
    Ok(())
}

fn filter_semantics(filter: &Option<String>, prefilter: bool) -> FilterSemantics {
    match (filter, prefilter) {
        (None, _) => FilterSemantics::NotRequested,
        (Some(_), true) => FilterSemantics::Prefilter,
        (Some(_), false) => FilterSemantics::Postfilter,
    }
}

fn hybrid_data_fields(
    schema: &ArrowSchema,
    projection: &[String],
    table: &str,
) -> Result<Vec<FieldRef>> {
    let fields = if projection.is_empty() {
        schema.fields().to_vec()
    } else {
        projection
            .iter()
            .map(|name| {
                schema
                    .field_with_name(name)
                    .cloned()
                    .map(Arc::new)
                    .map_err(|_| LanceError::UnknownColumn {
                        table: table.to_owned(),
                        column: name.clone(),
                    })
            })
            .collect::<Result<Vec<_>>>()?
    };
    for field in &fields {
        if is_hybrid_reserved_column(field.name()) {
            return Err(LanceError::invalid_input(
                "projection",
                format!(
                    "hybrid result column `{}` conflicts with native or component evidence columns",
                    field.name()
                ),
            ));
        }
    }
    Ok(fields)
}

fn is_hybrid_reserved_column(name: &str) -> bool {
    matches!(
        name,
        ROW_ID_COLUMN
            | "_rowaddr"
            | "_distance"
            | NATIVE_FTS_SCORE_COLUMN
            | "_doc_index"
            | VECTOR_RANK_COLUMN
            | FTS_RANK_COLUMN
            | VECTOR_SCORE_COLUMN
            | FTS_SCORE_COLUMN
            | RRF_SCORE_COLUMN
    )
}

fn combine_batches(schema: SchemaRef, batches: Vec<RecordBatch>) -> Result<RecordBatch> {
    if batches.is_empty() {
        return Ok(RecordBatch::new_empty(schema));
    }
    concat_batches(&schema, batches.iter()).map_err(|source| LanceError::Arrow {
        operation: "combine hybrid component batches",
        source,
    })
}
