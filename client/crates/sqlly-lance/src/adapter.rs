use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use arrow_array::Float32Array;
use arrow_schema::{DataType, FieldRef, Schema as ArrowSchema};
use datafusion::datasource::TableProvider;
use futures::TryStreamExt;
use lance::Dataset;
use lance::datafusion::LanceTableProvider;
use lance::index::DatasetIndexExt;
use lance::io::RecordBatchStream as _;
use lance_linalg::distance::MetricType;
use lancedb::query::{ExecutableQuery, QueryBase, Select};
use lancedb::table::datafusion::BaseTableAdapter;
use lancedb::{Connection, DistanceType as LanceDbDistanceType, Table};
use tokio_util::sync::CancellationToken;

use crate::error::{LanceError, Result};
use crate::model::*;
use crate::path;
use crate::sql;
use crate::stream::{BatchStream, cancellable};

#[path = "adapter_configure.rs"]
mod configure;
#[path = "adapter_reads.rs"]
mod reads;
#[path = "adapter_validate.rs"]
mod validate;
pub(crate) use configure::*;
pub(crate) use validate::*;

#[derive(Clone)]
pub struct LanceAdapter {
    pub(crate) inner: Inner,
    pub(crate) info: ConnectionInfo,
    pub(crate) capabilities: Capabilities,
    /// Removes this connection's credentials from error text (cloud only).
    pub(crate) redactor: Option<crate::remote::Redactor>,
    pub(crate) mutations: Option<Arc<crate::mutation::MutationState>>,
    pub(crate) catalog_previews: Arc<crate::ddl::CatalogPreviewStore>,
}

pub(crate) type SharedDataset = Arc<Mutex<Dataset>>;

#[derive(Clone)]
pub(crate) enum Inner {
    Raw {
        dataset: SharedDataset,
        table_name: String,
    },
    Embedded {
        connection: Connection,
    },
}

pub(crate) fn dataset_snapshot(dataset: &SharedDataset) -> Arc<Dataset> {
    Arc::new(
        dataset
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    )
}

pub(crate) fn replace_dataset(dataset: &SharedDataset, replacement: Dataset) {
    *dataset
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = replacement;
}

pub(crate) enum ResolvedTable {
    Raw {
        name: String,
        version: u64,
        dataset: Arc<Dataset>,
    },
    Embedded {
        name: String,
        version: u64,
        table: Table,
    },
}

impl ResolvedTable {
    fn name(&self) -> &str {
        match self {
            Self::Raw { name, .. } | Self::Embedded { name, .. } => name,
        }
    }

    pub(crate) fn version(&self) -> u64 {
        match self {
            Self::Raw { version, .. } | Self::Embedded { version, .. } => *version,
        }
    }

    fn provenance(&self, registration_name: &str) -> crate::model::ResolvedTable {
        crate::model::ResolvedTable {
            table: self.name().to_owned(),
            registration_name: registration_name.to_owned(),
            version: self.version(),
        }
    }
}

impl LanceAdapter {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_kind(path, ConnectionKind::Auto, &CancellationToken::new()).await
    }

    pub async fn open_raw(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_kind(path, ConnectionKind::RawLance, &CancellationToken::new()).await
    }

    pub async fn open_embedded(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_kind(
            path,
            ConnectionKind::EmbeddedLanceDb,
            &CancellationToken::new(),
        )
        .await
    }

    pub async fn open_with_kind(
        path: impl AsRef<Path>,
        kind: ConnectionKind,
        cancellation: &CancellationToken,
    ) -> Result<Self> {
        let validated = path::validate_directory(path.as_ref())?;
        let kind = match kind {
            ConnectionKind::Auto => path::detect_kind(&validated.canonical)?,
            explicit => explicit,
        };
        match kind {
            ConnectionKind::Auto => unreachable!("automatic discovery resolved a backend"),
            ConnectionKind::RawLance => {
                let table_name = path::validate_raw(&validated.canonical)?;
                let sdk_path = validated.sdk_path.clone();
                let dataset = cancellable(
                    async move {
                        Dataset::open(&sdk_path)
                            .await
                            .map_err(LanceError::lance("open dataset"))
                    },
                    cancellation,
                )
                .await?;
                let backend = BackendKind::RawLance;
                Ok(Self {
                    inner: Inner::Raw {
                        dataset: Arc::new(Mutex::new(dataset)),
                        table_name,
                    },
                    info: ConnectionInfo {
                        backend,
                        path: validated.canonical,
                        remote: None,
                    },
                    capabilities: Capabilities::local(backend),
                    redactor: None,
                    mutations: None,
                    catalog_previews: Arc::new(crate::ddl::CatalogPreviewStore::default()),
                })
            }
            ConnectionKind::EmbeddedLanceDb => {
                let sdk_path = validated.sdk_path.clone();
                let connection = cancellable(
                    async move {
                        lancedb::connect(&sdk_path)
                            .execute()
                            .await
                            .map_err(LanceError::lancedb("connect to embedded database"))
                    },
                    cancellation,
                )
                .await?;
                let backend = BackendKind::EmbeddedLanceDb;
                Ok(Self {
                    inner: Inner::Embedded { connection },
                    info: ConnectionInfo {
                        backend,
                        path: validated.canonical,
                        remote: None,
                    },
                    capabilities: Capabilities::local(backend),
                    redactor: None,
                    mutations: None,
                    catalog_previews: Arc::new(crate::ddl::CatalogPreviewStore::default()),
                })
            }
        }
    }

    pub async fn open_writable(
        path: impl AsRef<Path>,
        profile_allows_mutations: bool,
    ) -> Result<Self> {
        Self::open_writable_with_kind(
            path,
            ConnectionKind::Auto,
            profile_allows_mutations,
            &CancellationToken::new(),
        )
        .await
    }

    pub async fn open_writable_raw(
        path: impl AsRef<Path>,
        profile_allows_mutations: bool,
    ) -> Result<Self> {
        Self::open_writable_with_kind(
            path,
            ConnectionKind::RawLance,
            profile_allows_mutations,
            &CancellationToken::new(),
        )
        .await
    }

    pub async fn open_writable_embedded(
        path: impl AsRef<Path>,
        profile_allows_mutations: bool,
    ) -> Result<Self> {
        Self::open_writable_with_kind(
            path,
            ConnectionKind::EmbeddedLanceDb,
            profile_allows_mutations,
            &CancellationToken::new(),
        )
        .await
    }

    pub async fn open_writable_with_kind(
        path: impl AsRef<Path>,
        kind: ConnectionKind,
        profile_allows_mutations: bool,
        cancellation: &CancellationToken,
    ) -> Result<Self> {
        if !profile_allows_mutations {
            return Err(LanceError::MutationPermissionDenied {
                operation: "open writable adapter",
            });
        }
        let mut adapter = Self::open_with_kind(path, kind, cancellation).await?;
        adapter.capabilities = Capabilities::local_writable(adapter.backend());
        adapter.mutations = Some(Arc::new(crate::mutation::MutationState::default()));
        Ok(adapter)
    }

    pub fn is_writable(&self) -> bool {
        self.mutations.is_some()
    }

    pub fn info(&self) -> &ConnectionInfo {
        &self.info
    }

    pub fn backend(&self) -> BackendKind {
        self.info.backend
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// Narrows one capability, e.g. from a profile or access policy. Never widens: asking for
    /// `Supported` is rejected, so a policy cannot switch on what the backend lacks. Every
    /// read and write path checks the narrowed state before touching the engine.
    pub fn restrict_capability(
        &mut self,
        kind: CapabilityKind,
        state: CapabilityState,
        reason: impl Into<String>,
    ) -> Result<()> {
        if state == CapabilityState::Supported {
            return Err(LanceError::invalid_input(
                "capability state",
                "a restriction cannot mark a capability supported",
            ));
        }
        self.capabilities
            .set(kind, Capability::with_state(state, Some(reason.into())));
        Ok(())
    }

    /// A read-only raw adapter over an already checked-out dataset (tag, branch, or version).
    ///
    /// The view keeps this adapter's connection identity but can never mutate: it has no
    /// mutation state and advertises read-only capabilities.
    pub(crate) fn read_only_view(&self, dataset: Dataset, table_name: String) -> Self {
        let mut view = self.clone();
        view.inner = Inner::Raw {
            dataset: Arc::new(Mutex::new(dataset)),
            table_name,
        };
        view.capabilities = Capabilities::local(BackendKind::RawLance);
        view.info.backend = BackendKind::RawLance;
        view.mutations = None;
        view.catalog_previews = Arc::new(crate::ddl::CatalogPreviewStore::default());
        view
    }

    pub async fn list_tables(
        &self,
        request: TablePageRequest,
        cancellation: &CancellationToken,
    ) -> Result<TablePage> {
        validate_page(&request)?;
        self.capabilities
            .require_read(CapabilityKind::TableDiscovery, "list tables")?;
        match &self.inner {
            Inner::Raw { table_name, .. } => {
                if cancellation.is_cancelled() {
                    return Err(LanceError::Cancelled);
                }
                let visible = request
                    .start_after
                    .as_ref()
                    .is_none_or(|cursor| table_name > cursor);
                let tables = if visible {
                    vec![TableInfo {
                        name: table_name.clone(),
                    }]
                } else {
                    Vec::new()
                };
                Ok(TablePage {
                    tables,
                    next_cursor: None,
                })
            }
            Inner::Embedded { connection } => {
                let mut builder = connection.table_names().limit(request.limit + 1);
                if let Some(cursor) = &request.start_after {
                    builder = builder.start_after(cursor.clone());
                }
                let mut names = cancellable(
                    async move {
                        builder
                            .execute()
                            .await
                            .map_err(LanceError::lancedb("list tables"))
                    },
                    cancellation,
                )
                .await?;
                let has_more = names.len() > request.limit as usize;
                names.truncate(request.limit as usize);
                let next_cursor = if has_more {
                    names.last().cloned()
                } else {
                    None
                };
                Ok(TablePage {
                    tables: names.into_iter().map(|name| TableInfo { name }).collect(),
                    next_cursor,
                })
            }
        }
    }

    pub async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: &CancellationToken,
    ) -> Result<SchemaMetadata> {
        self.capabilities
            .require_read(CapabilityKind::SchemaMetadata, "read table schema")?;
        let resolved = self.resolve_table(table, version, cancellation).await?;
        let schema = match &resolved {
            ResolvedTable::Raw { dataset, .. } => Arc::new(ArrowSchema::from(dataset.schema())),
            ResolvedTable::Embedded { table, .. } => {
                cancellable(
                    async {
                        table
                            .schema()
                            .await
                            .map_err(LanceError::lancedb("read table schema"))
                    },
                    cancellation,
                )
                .await?
            }
        };
        let vector_candidates = vector_candidates(&schema);
        Ok(SchemaMetadata {
            table: resolved.name().to_owned(),
            resolved_version: resolved.version(),
            arrow_schema: schema,
            vector_candidates,
        })
    }

    pub async fn indexes(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: &CancellationToken,
    ) -> Result<IndexList> {
        self.capabilities
            .require_read(CapabilityKind::IndexMetadata, "list indices")?;
        let resolved = self.resolve_table(table, version, cancellation).await?;
        let indices = match &resolved {
            ResolvedTable::Raw { dataset, name, .. } => {
                let descriptions = cancellable(
                    async {
                        dataset
                            .describe_indices(None)
                            .await
                            .map_err(LanceError::lance("describe indices"))
                    },
                    cancellation,
                )
                .await?;
                let mut indices = Vec::with_capacity(descriptions.len());
                for description in descriptions {
                    let mut field_ids = Vec::with_capacity(description.field_ids().len());
                    for field_id in description.field_ids() {
                        field_ids.push(i32::try_from(*field_id).map_err(|_| {
                            LanceError::MetadataUnavailable {
                                table: name.clone(),
                                metadata: "index field id",
                                reason: format!(
                                    "field id {field_id} exceeds the Arrow field-id range"
                                ),
                            }
                        })?);
                    }
                    let mut columns = Vec::with_capacity(field_ids.len());
                    for field_id in &field_ids {
                        let field = dataset.schema().field_by_id(*field_id).ok_or_else(|| {
                            LanceError::MetadataUnavailable {
                                table: name.clone(),
                                metadata: "index column name",
                                reason: format!(
                                    "field id {field_id} is absent from the resolved schema"
                                ),
                            }
                        })?;
                        columns.push(field.name.clone());
                    }
                    let details =
                        description
                            .details()
                            .map_err(|error| LanceError::MetadataUnavailable {
                                table: name.clone(),
                                metadata: "index details",
                                reason: error.to_string(),
                            })?;
                    let details =
                        serde_json::from_str(&details).map_err(|source| LanceError::Json {
                            operation: "decode index details",
                            source,
                        })?;
                    let segments = description.metadata();
                    let mut dataset_versions: Vec<u64> = segments
                        .iter()
                        .map(|segment| segment.dataset_version)
                        .collect();
                    dataset_versions.sort_unstable();
                    dataset_versions.dedup();
                    let mut index_versions: Vec<i32> = segments
                        .iter()
                        .map(|segment| segment.index_version)
                        .collect();
                    index_versions.sort_unstable();
                    index_versions.dedup();
                    indices.push(IndexMetadata {
                        id: segments.first().map(|segment| segment.uuid.to_string()),
                        name: description.name().to_owned(),
                        index_type: description.index_type().to_owned(),
                        type_url: Some(description.type_url().to_owned()),
                        columns,
                        field_ids: Some(field_ids),
                        dataset_versions: Some(dataset_versions),
                        index_versions: Some(index_versions),
                        created_at: segments
                            .iter()
                            .filter_map(|segment| segment.created_at)
                            .min(),
                        indexed_rows: Some(description.rows_indexed()),
                        unindexed_rows: None,
                        size_bytes: description.total_size_bytes(),
                        segment_count: Some(u32::try_from(segments.len()).map_err(|_| {
                            LanceError::invalid_input("index segment count", "value exceeds u32")
                        })?),
                        details: Some(details),
                    });
                }
                indices
            }
            ResolvedTable::Embedded { table, .. } => {
                let configurations = cancellable(
                    async {
                        table
                            .list_indices()
                            .await
                            .map_err(LanceError::lancedb("list indices"))
                    },
                    cancellation,
                )
                .await?;
                let mut indices = Vec::with_capacity(configurations.len());
                for configuration in configurations {
                    let details = configuration
                        .index_details
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|source| LanceError::Json {
                            operation: "decode LanceDB index details",
                            source,
                        })?;
                    indices.push(IndexMetadata {
                        id: configuration.index_uuid,
                        name: configuration.name,
                        index_type: configuration.index_type.to_string(),
                        type_url: configuration.type_url,
                        columns: configuration.columns,
                        field_ids: None,
                        dataset_versions: None,
                        index_versions: configuration.index_version.map(|version| vec![version]),
                        created_at: configuration.created_at,
                        indexed_rows: configuration.num_indexed_rows,
                        unindexed_rows: configuration.num_unindexed_rows,
                        size_bytes: configuration.size_bytes,
                        segment_count: configuration.num_segments,
                        details,
                    });
                }
                indices
            }
        };
        Ok(IndexList {
            table: resolved.name().to_owned(),
            resolved_version: resolved.version(),
            indices,
        })
    }

    pub async fn versions(
        &self,
        table: &str,
        cancellation: &CancellationToken,
    ) -> Result<VersionList> {
        self.capabilities
            .require_read(CapabilityKind::VersionMetadata, "list versions")?;
        let resolved = self.resolve_table(table, None, cancellation).await?;
        let versions = match &resolved {
            ResolvedTable::Raw { dataset, .. } => cancellable(
                async {
                    dataset
                        .versions_with_options(0, None, true)
                        .await
                        .map_err(LanceError::lance("list dataset versions"))
                },
                cancellation,
            )
            .await?
            .into_iter()
            .map(map_version)
            .collect(),
            ResolvedTable::Embedded { table, .. } => cancellable(
                async {
                    table
                        .list_versions()
                        .await
                        .map_err(LanceError::lancedb("list table versions"))
                },
                cancellation,
            )
            .await?
            .into_iter()
            .map(map_version)
            .collect(),
        };
        Ok(VersionList {
            table: resolved.name().to_owned(),
            resolved_version: resolved.version(),
            versions,
        })
    }

    pub(crate) async fn resolve_table(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: &CancellationToken,
    ) -> Result<ResolvedTable> {
        validate_table_name(table)?;
        if version == Some(0) {
            return Err(LanceError::invalid_input(
                "version",
                "dataset versions start at 1",
            ));
        }
        match &self.inner {
            Inner::Raw {
                dataset,
                table_name,
            } => {
                if table != table_name {
                    return Err(LanceError::UnknownTable {
                        backend: self.backend(),
                        table: table.to_owned(),
                    });
                }
                let snapshot = dataset_snapshot(dataset);
                let dataset = match version {
                    Some(version) => Arc::new(
                        cancellable(
                            async {
                                snapshot
                                    .checkout_version(version)
                                    .await
                                    .map_err(LanceError::lance("checkout dataset version"))
                            },
                            cancellation,
                        )
                        .await?,
                    ),
                    None => snapshot,
                };
                Ok(ResolvedTable::Raw {
                    name: table_name.clone(),
                    version: dataset.version().version,
                    dataset,
                })
            }
            Inner::Embedded { connection } => {
                let backend = self.backend();
                let table_name = table.to_owned();
                let mut builder = connection.open_table(table);
                if let Some(version) = version {
                    builder = builder.version(version);
                }
                let table_handle = cancellable(
                    async move {
                        builder.execute().await.map_err(|source| match source {
                            lancedb::Error::TableNotFound { .. } => LanceError::UnknownTable {
                                backend,
                                table: table_name,
                            },
                            other => LanceError::LanceDb {
                                operation: "open table",
                                source: other,
                            },
                        })
                    },
                    cancellation,
                )
                .await?;
                let resolved_version = cancellable(
                    async {
                        table_handle
                            .version()
                            .await
                            .map_err(LanceError::lancedb("resolve table version"))
                    },
                    cancellation,
                )
                .await?;
                Ok(ResolvedTable::Embedded {
                    name: table.to_owned(),
                    version: resolved_version,
                    table: table_handle,
                })
            }
        }
    }

    pub(crate) fn run_provenance(
        &self,
        table: &ResolvedTable,
        registration_name: &str,
    ) -> RunProvenance {
        RunProvenance {
            backend: self.backend(),
            sdk: self.capabilities.sdk.clone(),
            tables: vec![table.provenance(registration_name)],
        }
    }
}

/// Search capability for one mode, checked before the engine runs anything.
impl LanceAdapter {
    pub(crate) fn require_search(&self, mode: SearchMode) -> Result<()> {
        match mode {
            SearchMode::Exact => self
                .capabilities
                .require_read(CapabilityKind::ExactSearch, "exact vector search"),
            SearchMode::Approximate => self.capabilities.require_read(
                CapabilityKind::ApproximateSearch,
                "approximate vector search",
            ),
        }
    }
}

pub(crate) struct ScopedSql {
    pub(crate) context: datafusion::prelude::SessionContext,
    pub(crate) tables: Vec<crate::model::ResolvedTable>,
}
