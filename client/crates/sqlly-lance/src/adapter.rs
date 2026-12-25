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
pub use validate::validate_search;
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
        pinned_version: bool,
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
                        pinned_version: false,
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
    /// The view keeps this adapter's connection identity and non-write capability
    /// restrictions, while clamping all write capabilities to read-only.
    pub(crate) fn read_only_view(&self, dataset: Dataset, table_name: String) -> Self {
        let mut view = self.clone();
        view.inner = Inner::Raw {
            dataset: Arc::new(Mutex::new(dataset)),
            table_name,
            pinned_version: true,
        };
        let mut caps = self.capabilities.clone();
        let ro_reason = "historical checkouts are read-only";
        for kind in [
            CapabilityKind::Mutations,
            CapabilityKind::IndexMaintenance,
            CapabilityKind::VersionCleanup,
        ] {
            if caps
                .get(kind)
                .is_some_and(|c| c.state == CapabilityState::Supported)
            {
                caps.set(
                    kind,
                    Capability::with_state(
                        CapabilityState::PermissionDenied,
                        Some(ro_reason.to_owned()),
                    ),
                );
            }
        }
        view.capabilities = caps;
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
                let total_rows = cancellable(
                    async {
                        dataset
                            .count_rows(None)
                            .await
                            .map_err(LanceError::lance("count rows for index coverage"))
                    },
                    cancellation,
                )
                .await
                .ok()
                .map(|count| count as u64);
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
                        unindexed_rows: total_rows
                            .map(|total| total.saturating_sub(description.rows_indexed())),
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
                pinned_version,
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
                    None if *pinned_version => snapshot,
                    None => {
                        let latest = cancellable(
                            async {
                                let mut ds = snapshot.as_ref().clone();
                                if let Ok(latest_id) = ds.latest_version_id().await
                                    && latest_id != ds.version().version
                                {
                                    ds.checkout_latest()
                                        .await
                                        .map_err(LanceError::lance("checkout latest version"))?;
                                    return Ok(Some(Arc::new(ds)));
                                }
                                Ok(None)
                            },
                            cancellation,
                        )
                        .await?;
                        if let Some(refreshed) = latest {
                            *dataset.lock().unwrap_or_else(|e| e.into_inner()) =
                                refreshed.as_ref().clone();
                            refreshed
                        } else {
                            snapshot
                        }
                    }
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

    /// Lists child namespaces under `parent` (pass `&[]` for top-level namespaces).
    /// Raw `.lance` datasets have no namespace catalog and gracefully return an empty list.
    pub async fn list_namespaces(
        &self,
        parent: &[String],
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>> {
        self.capabilities
            .require_read(CapabilityKind::TableDiscovery, "list namespaces")?;
        for segment in parent {
            if segment.trim().is_empty() {
                return Err(LanceError::invalid_input(
                    "namespace",
                    "namespace path segments must not be empty",
                ));
            }
        }
        match &self.inner {
            Inner::Raw { .. } => {
                if cancellation.is_cancelled() {
                    return Err(LanceError::Cancelled);
                }
                Ok(Vec::new())
            }
            Inner::Embedded { connection } => {
                let mut listing =
                    connection.list_namespaces(parent, lancedb::listing::ListingOptions::default());
                let mut namespaces: Vec<String> = cancellable(
                    async move {
                        let mut collected = Vec::new();
                        while let Some(page) = listing
                            .next_page()
                            .await
                            .map_err(LanceError::lancedb("list namespaces"))?
                        {
                            collected.extend(page.items);
                        }
                        Ok(collected)
                    },
                    cancellation,
                )
                .await?;
                namespaces.sort();
                namespaces.dedup();
                Ok(namespaces)
            }
        }
    }

    /// Creates a namespace at `namespace_path` (e.g. `&["analytics".into()]`).
    /// Raw `.lance` datasets do not support namespaces and return `UnsupportedOperation`.
    pub async fn create_namespace(
        &self,
        namespace_path: &[String],
        cancellation: &CancellationToken,
    ) -> Result<()> {
        validate_namespace_path(namespace_path)?;
        self.capabilities
            .require(CapabilityKind::Mutations, "create namespace")?;
        if self.mutations.is_none() {
            return Err(LanceError::MutationPermissionDenied {
                operation: "create namespace",
            });
        }
        match &self.inner {
            Inner::Raw { .. } => Err(LanceError::unsupported(
                "create namespace",
                "standalone raw Lance datasets do not support namespaces",
            )),
            Inner::Embedded { connection } => {
                let request = serde_json::from_value(serde_json::json!({
                    "id": namespace_path,
                }))
                .map_err(|source| LanceError::Json {
                    operation: "build create namespace request",
                    source,
                })?;
                let connection = connection.clone();
                cancellable(
                    async move {
                        connection
                            .create_namespace(request)
                            .await
                            .map_err(LanceError::lancedb("create namespace"))?;
                        Ok(())
                    },
                    cancellation,
                )
                .await
            }
        }
    }

    /// Drops an existing namespace at `namespace_path`.
    /// Raw `.lance` datasets do not support namespaces and return `UnsupportedOperation`.
    pub async fn drop_namespace(
        &self,
        namespace_path: &[String],
        cancellation: &CancellationToken,
    ) -> Result<()> {
        validate_namespace_path(namespace_path)?;
        self.capabilities
            .require(CapabilityKind::Mutations, "drop namespace")?;
        if self.mutations.is_none() {
            return Err(LanceError::MutationPermissionDenied {
                operation: "drop namespace",
            });
        }
        match &self.inner {
            Inner::Raw { .. } => Err(LanceError::unsupported(
                "drop namespace",
                "standalone raw Lance datasets do not support namespaces",
            )),
            Inner::Embedded { connection } => {
                let request = serde_json::from_value(serde_json::json!({
                    "id": namespace_path,
                }))
                .map_err(|source| LanceError::Json {
                    operation: "build drop namespace request",
                    source,
                })?;
                let connection = connection.clone();
                cancellable(
                    async move {
                        connection
                            .drop_namespace(request)
                            .await
                            .map_err(LanceError::lancedb("drop namespace"))?;
                        Ok(())
                    },
                    cancellation,
                )
                .await
            }
        }
    }

    /// Lists tables inside `namespace_path`. When `namespace_path` is empty,
    /// delegates to [`LanceAdapter::list_tables`]. Raw `.lance` datasets have
    /// no child namespaces and return an empty page for non-empty paths.
    pub async fn list_tables_in_namespace(
        &self,
        namespace_path: &[String],
        request: TablePageRequest,
        cancellation: &CancellationToken,
    ) -> Result<TablePage> {
        if namespace_path.is_empty() {
            return self.list_tables(request, cancellation).await;
        }
        validate_namespace_path(namespace_path)?;
        validate_page(&request)?;
        self.capabilities
            .require_read(CapabilityKind::TableDiscovery, "list tables in namespace")?;
        match &self.inner {
            Inner::Raw { .. } => {
                if cancellation.is_cancelled() {
                    return Err(LanceError::Cancelled);
                }
                Ok(TablePage {
                    tables: Vec::new(),
                    next_cursor: None,
                })
            }
            Inner::Embedded { connection } => {
                let mut builder = connection
                    .table_names()
                    .namespace(namespace_path.to_vec())
                    .limit(request.limit + 1);
                if let Some(cursor) = &request.start_after {
                    builder = builder.start_after(cursor.clone());
                }
                let mut names = cancellable(
                    async move {
                        builder
                            .execute()
                            .await
                            .map_err(LanceError::lancedb("list tables in namespace"))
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

    /// Reads the Arrow schema and vector column candidates for a table inside `namespace_path`.
    /// When `namespace_path` is empty, delegates to [`LanceAdapter::schema`].
    pub async fn schema_in_namespace(
        &self,
        namespace_path: &[String],
        table: &str,
        version: Option<u64>,
        cancellation: &CancellationToken,
    ) -> Result<SchemaMetadata> {
        if namespace_path.is_empty() {
            return self.schema(table, version, cancellation).await;
        }
        validate_namespace_path(namespace_path)?;
        validate_table_name(table)?;
        if version == Some(0) {
            return Err(LanceError::invalid_input(
                "version",
                "dataset versions start at 1",
            ));
        }
        self.capabilities
            .require_read(CapabilityKind::SchemaMetadata, "read table schema")?;
        match &self.inner {
            Inner::Raw { .. } => Err(LanceError::UnknownTable {
                backend: self.backend(),
                table: table.to_owned(),
            }),
            Inner::Embedded { connection } => {
                let backend = self.backend();
                let table_name = table.to_owned();
                let mut builder = connection
                    .open_table(table)
                    .namespace(namespace_path.to_vec());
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
                                operation: "open table in namespace",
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
                let schema = cancellable(
                    async {
                        table_handle
                            .schema()
                            .await
                            .map_err(LanceError::lancedb("read table schema"))
                    },
                    cancellation,
                )
                .await?;
                let vector_candidates = vector_candidates(&schema);
                Ok(SchemaMetadata {
                    table: table.to_owned(),
                    resolved_version,
                    arrow_schema: schema,
                    vector_candidates,
                })
            }
        }
    }

    /// Compacts fragments directly on a local writable dataset (including standalone
    /// raw `.lance` datasets) without pruning retained versions.
    pub async fn compact_raw_dataset(
        &self,
        table: &str,
        cancellation: &CancellationToken,
    ) -> Result<crate::jobs::RawCompactionReceipt> {
        self.capabilities
            .require(CapabilityKind::Mutations, "compact dataset")?;
        let state = self
            .mutations
            .clone()
            .ok_or(LanceError::MutationPermissionDenied {
                operation: "compact dataset",
            })?;
        let _commit_guard = state.commit_lock().lock().await;
        let mut dataset = self.head_dataset(table, cancellation).await?;
        let previous_version = dataset.version_id();
        let metrics = cancellable(
            async {
                lance::dataset::optimize::compact_files(
                    &mut dataset,
                    lance::dataset::optimize::CompactionOptions::default(),
                    None,
                )
                .await
                .map_err(LanceError::lance("compact dataset"))
            },
            cancellation,
        )
        .await?;
        let new_version = dataset.version_id();
        if let Inner::Raw {
            dataset: shared, ..
        } = &self.inner
        {
            replace_dataset(shared, dataset);
        }
        Ok(crate::jobs::RawCompactionReceipt {
            table: table.to_owned(),
            previous_version,
            new_version,
            fragments_removed: metrics.fragments_removed,
            fragments_added: metrics.fragments_added,
            files_removed: metrics.files_removed,
            files_added: metrics.files_added,
            committed_at: chrono::Utc::now(),
        })
    }

    /// Creates a scalar, full-text, or vector index directly on a local writable
    /// dataset (including standalone raw `.lance` datasets).
    pub async fn create_raw_index(
        &self,
        table: &str,
        column: &str,
        name: Option<&str>,
        spec: &crate::ddl::IndexBuildSpec,
        cancellation: &CancellationToken,
    ) -> Result<crate::jobs::RawIndexReceipt> {
        self.capabilities
            .require(CapabilityKind::Mutations, "create index")?;
        self.capabilities
            .require(CapabilityKind::IndexMaintenance, "create index")?;
        let state = self
            .mutations
            .clone()
            .ok_or(LanceError::MutationPermissionDenied {
                operation: "create index",
            })?;
        if column.trim().is_empty() {
            return Err(LanceError::invalid_input(
                "column",
                "index column must not be empty",
            ));
        }
        let (index_type, params) = build_raw_index_params(spec)?;
        let clean_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let _commit_guard = state.commit_lock().lock().await;
        let mut dataset = self.head_dataset(table, cancellation).await?;
        if dataset.schema().field(column).is_none() {
            return Err(LanceError::UnknownColumn {
                table: table.to_owned(),
                column: column.to_owned(),
            });
        }
        let previous_version = dataset.version_id();
        let created = cancellable(
            async {
                dataset
                    .create_index(
                        &[column],
                        index_type,
                        clean_name.clone(),
                        params.as_ref(),
                        true,
                    )
                    .await
                    .map_err(LanceError::lance("create dataset index"))
            },
            cancellation,
        )
        .await?;
        let new_version = dataset.version_id();
        if let Inner::Raw {
            dataset: shared, ..
        } = &self.inner
        {
            replace_dataset(shared, dataset);
        }
        Ok(crate::jobs::RawIndexReceipt {
            table: table.to_owned(),
            previous_version,
            new_version,
            index_name: Some(created.name.clone()),
            summary: format!(
                "Created index `{}` on `{table}.{column}` ({previous_version} -> {new_version})",
                created.name
            ),
            committed_at: chrono::Utc::now(),
        })
    }

    /// Drops an existing index by name directly on a local writable dataset
    /// (including standalone raw `.lance` datasets).
    pub async fn drop_raw_index(
        &self,
        table: &str,
        index_name: &str,
        cancellation: &CancellationToken,
    ) -> Result<crate::jobs::RawIndexReceipt> {
        self.capabilities
            .require(CapabilityKind::Mutations, "drop index")?;
        self.capabilities
            .require(CapabilityKind::IndexMaintenance, "drop index")?;
        let state = self
            .mutations
            .clone()
            .ok_or(LanceError::MutationPermissionDenied {
                operation: "drop index",
            })?;
        if index_name.trim().is_empty() {
            return Err(LanceError::invalid_input(
                "index_name",
                "index name must not be empty",
            ));
        }
        let existing = self.indexes(table, None, cancellation).await?;
        if !existing.indices.iter().any(|idx| idx.name == index_name) {
            return Err(LanceError::invalid_input(
                "index_name",
                format!("index `{index_name}` does not exist on `{table}`"),
            ));
        }
        let _commit_guard = state.commit_lock().lock().await;
        let mut dataset = self.head_dataset(table, cancellation).await?;
        let previous_version = dataset.version_id();
        cancellable(
            async {
                dataset
                    .drop_index(index_name)
                    .await
                    .map_err(LanceError::lance("drop dataset index"))
            },
            cancellation,
        )
        .await?;
        let new_version = dataset.version_id();
        if let Inner::Raw {
            dataset: shared, ..
        } = &self.inner
        {
            replace_dataset(shared, dataset);
        }
        Ok(crate::jobs::RawIndexReceipt {
            table: table.to_owned(),
            previous_version,
            new_version,
            index_name: Some(index_name.to_owned()),
            summary: format!(
                "Dropped index `{index_name}` from `{table}` ({previous_version} -> {new_version})"
            ),
            committed_at: chrono::Utc::now(),
        })
    }

    /// Refreshes or retrains existing indices directly on a local writable dataset
    /// (including standalone raw `.lance` datasets). Passing an empty `index_names`
    /// slice optimizes every index on the dataset.
    pub async fn optimize_raw_indices(
        &self,
        table: &str,
        index_names: &[String],
        retrain: bool,
        cancellation: &CancellationToken,
    ) -> Result<crate::jobs::RawIndexReceipt> {
        self.capabilities
            .require(CapabilityKind::Mutations, "optimize indices")?;
        self.capabilities
            .require(CapabilityKind::IndexMaintenance, "optimize indices")?;
        let state = self
            .mutations
            .clone()
            .ok_or(LanceError::MutationPermissionDenied {
                operation: "optimize indices",
            })?;
        let existing = self.indexes(table, None, cancellation).await?;
        if existing.indices.is_empty() {
            return Err(LanceError::invalid_input(
                "index_names",
                format!("table `{table}` has no indices to optimize"),
            ));
        }
        for name in index_names {
            if !existing.indices.iter().any(|idx| &idx.name == name) {
                return Err(LanceError::invalid_input(
                    "index_names",
                    format!("index `{name}` does not exist on `{table}`"),
                ));
            }
        }
        let _commit_guard = state.commit_lock().lock().await;
        let mut dataset = self.head_dataset(table, cancellation).await?;
        let previous_version = dataset.version_id();
        let mut options = lance_index::optimize::OptimizeOptions::default();
        options.index_names = (!index_names.is_empty()).then(|| index_names.to_vec());
        options.retrain = retrain;
        cancellable(
            async {
                dataset
                    .optimize_indices(&options)
                    .await
                    .map_err(LanceError::lance("optimize dataset indices"))
            },
            cancellation,
        )
        .await?;
        let new_version = dataset.version_id();
        if let Inner::Raw {
            dataset: shared, ..
        } = &self.inner
        {
            replace_dataset(shared, dataset);
        }
        let scope = if index_names.is_empty() {
            "all indices".to_owned()
        } else {
            index_names.join(", ")
        };
        let action = if retrain { "Retrained" } else { "Refreshed" };
        Ok(crate::jobs::RawIndexReceipt {
            table: table.to_owned(),
            previous_version,
            new_version,
            index_name: (index_names.len() == 1).then(|| index_names[0].clone()),
            summary: format!(
                "{action} indices on `{table}` ({scope}) ({previous_version} -> {new_version})"
            ),
            committed_at: chrono::Utc::now(),
        })
    }
}

fn validate_namespace_path(namespace_path: &[String]) -> Result<()> {
    if namespace_path.is_empty() {
        return Err(LanceError::invalid_input(
            "namespace",
            "namespace path must not be empty",
        ));
    }
    for segment in namespace_path {
        if segment.trim().is_empty() {
            return Err(LanceError::invalid_input(
                "namespace",
                "namespace path segments must not be empty",
            ));
        }
    }
    Ok(())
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
