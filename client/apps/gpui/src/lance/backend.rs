use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt;
use sqlly_core::{CellValue, ConnectionProfile, DisplayMessage, ResultColumn, StudioError};
use sqlly_engines::lance::{arrow, open_client_cancellable};
use sqlly_lance::history::{DatasetRefs, RefSelector};
use sqlly_lance::remote::RemoteConnectionInfo;
use sqlly_lance::{
    CancellationToken, Capabilities, ExplainRequest, ExplainTarget, IndexList, LanceAdapter,
    LanceError, PlanEvidence, ScanRequest, SchemaMetadata, SearchProvenance, SearchRequest,
    SqlRequest, SqlTable, TableOverview, VersionList,
};

use super::view_model::LanceErrorKind;

#[derive(Debug, Clone, PartialEq)]
pub struct BackendError {
    pub kind: LanceErrorKind,
    pub message: String,
    pub deferred: Option<DisplayMessage>,
}

impl BackendError {
    pub fn new(kind: LanceErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            deferred: None,
        }
    }

    /// A localized error safe to construct on a background thread; resolved to
    /// display text on the UI thread via [`Self::display_text`].
    pub fn deferred(kind: LanceErrorKind, message: DisplayMessage) -> Self {
        Self {
            kind,
            message: String::new(),
            deferred: Some(message),
        }
    }

    pub fn cancelled() -> Self {
        Self::new(LanceErrorKind::Cancelled, String::new())
    }

    /// Resolves the error message on the UI thread.
    pub fn display_text(&self) -> String {
        match &self.deferred {
            Some(message) => crate::localization::message(message),
            None => self.message.clone(),
        }
    }

    pub fn has_message(&self) -> bool {
        self.deferred.is_some() || !self.message.is_empty()
    }

    fn from_lance(error: LanceError) -> Self {
        let kind = match &error {
            LanceError::Cancelled => LanceErrorKind::Cancelled,
            // A server-managed operation is one this client does not run.
            LanceError::UnsupportedOperation { .. } | LanceError::ServerManaged { .. } => {
                LanceErrorKind::Unsupported
            }
            LanceError::PermissionDenied { .. } => LanceErrorKind::PermissionDenied,
            LanceError::MetadataUnavailable { .. } => LanceErrorKind::Unknown,
            LanceError::Io { source, .. }
                if source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                LanceErrorKind::PermissionDenied
            }
            _ => LanceErrorKind::Failed,
        };
        Self::new(kind, error.to_string())
    }

    fn from_studio(error: StudioError) -> Self {
        let kind = match &error {
            StudioError::QueryCancelled => LanceErrorKind::Cancelled,
            StudioError::CapabilityNotSupported(_)
            | StudioError::CapabilityNotSupportedMessage(_)
            | StudioError::NotImplemented(_) => LanceErrorKind::Unsupported,
            StudioError::PermissionDenied(_) | StudioError::PermissionDeniedMessage(_) => {
                LanceErrorKind::PermissionDenied
            }
            StudioError::Io(source) if source.kind() == std::io::ErrorKind::PermissionDenied => {
                LanceErrorKind::PermissionDenied
            }
            _ => LanceErrorKind::Failed,
        };
        Self::new(kind, error.to_string())
    }

    pub(crate) fn from_management(error: super::management_backend::ManagementError) -> Self {
        use super::management_backend::{DetectedClass, ManagementError};
        match error {
            ManagementError::Cancelled => Self::cancelled(),
            ManagementError::PermissionDenied(message) => {
                Self::new(LanceErrorKind::PermissionDenied, message)
            }
            ManagementError::Unsupported(message) => {
                Self::new(LanceErrorKind::Unsupported, message)
            }
            ManagementError::InvalidInput(message)
            | ManagementError::ApprovalExpired(message)
            | ManagementError::InvalidApproval(message)
            | ManagementError::Failed(message) => Self::new(LanceErrorKind::Failed, message),
            ManagementError::StaleHead { expected, actual } => Self::new(
                LanceErrorKind::Failed,
                format!("Expected version {expected}, found {actual}"),
            ),
            ManagementError::ExpectedRowCount { expected, actual } => Self::new(
                LanceErrorKind::Failed,
                format!("Expected {expected} rows, found {actual}"),
            ),
            ManagementError::OutcomeUnknown { reason, .. } => {
                Self::deferred(LanceErrorKind::Unknown, *reason)
            }
            ManagementError::Detected { class, message } => {
                let kind = match class {
                    DetectedClass::PermissionDenied => LanceErrorKind::PermissionDenied,
                    DetectedClass::Unsupported => LanceErrorKind::Unsupported,
                    DetectedClass::InvalidInput
                    | DetectedClass::InvalidApproval
                    | DetectedClass::Failed => LanceErrorKind::Failed,
                };
                Self::deferred(kind, *message)
            }
        }
    }
}

pub type BackendResult<T> = Result<T, BackendError>;

#[derive(Debug, Clone)]
pub struct TableRows {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    pub resolved_version: u64,
}

#[derive(Debug, Clone)]
pub struct SearchRows {
    pub table: TableRows,
    pub provenance: SearchProvenance,
    pub elapsed_ms: u128,
}

/// One window of rows for the Data grid. Filtering or ordering runs as
/// read-only DataFusion SQL over the one registered table (projection, filter
/// and limit push down into the Lance scan); a plain page is a native scan
/// with offset and limit.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PageRequest {
    pub table: String,
    pub version: Option<u64>,
    /// Columns to read, in display order. Empty reads every column.
    pub projection: Vec<String>,
    /// A DataFusion boolean expression, validated by the read-only SQL gate.
    pub filter: Option<String>,
    pub order_by: Option<PageOrder>,
    /// Selects rows by a stable ID value instead of by position; see
    /// [`RowKey`].
    pub key: Option<RowKey>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PageOrder {
    pub column: String,
    pub descending: bool,
}

/// A stable business/document ID (the ID role) used to find one row again,
/// so a re-read never trusts a physical row offset.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RowKey {
    pub column: String,
    pub value: RowKeyValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowKeyValue {
    Signed(i64),
    Unsigned(u64),
    Text(String),
}

impl RowKey {
    /// `"column" = literal`, with the literal quoted for DataFusion.
    pub fn predicate(&self) -> String {
        let literal = match &self.value {
            RowKeyValue::Signed(value) => value.to_string(),
            RowKeyValue::Unsigned(value) => value.to_string(),
            RowKeyValue::Text(value) => format!("'{}'", value.replace('\'', "''")),
        };
        format!("{} = {literal}", quote_identifier(&self.column))
    }
}

/// Registration name the page SQL reads from, so table names that DataFusion
/// would fold or reject never reach the parser.
pub const PAGE_RELATION: &str = "lance_page";

impl PageRequest {
    /// Whether the page needs the SQL path (filter or order) rather than a
    /// native scan.
    pub fn uses_sql(&self) -> bool {
        self.filter.is_some() || self.order_by.is_some() || self.key.is_some()
    }

    /// The DataFusion statement for the SQL path.
    pub fn sql(&self) -> String {
        let projection = if self.projection.is_empty() {
            "*".to_string()
        } else {
            self.projection
                .iter()
                .map(|column| quote_identifier(column))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut sql = format!("SELECT {projection} FROM {PAGE_RELATION}");
        let predicates: Vec<String> = self
            .filter
            .iter()
            .map(|filter| format!("({filter})"))
            .chain(self.key.iter().map(|key| format!("({})", key.predicate())))
            .collect();
        if !predicates.is_empty() {
            sql.push_str(&format!(" WHERE {}", predicates.join(" AND ")));
        }
        if let Some(order) = &self.order_by {
            sql.push_str(&format!(
                " ORDER BY {} {}",
                quote_identifier(&order.column),
                if order.descending { "DESC" } else { "ASC" }
            ));
        }
        sql.push_str(&format!(" LIMIT {} OFFSET {}", self.limit, self.offset));
        sql
    }
}

pub use super::model::quote_identifier;

#[derive(Debug, Clone)]
pub struct PageRows {
    pub table: TableRows,
    pub elapsed_ms: u128,
}

/// The table overview plus the connection facts the overview panel shows next
/// to it (CON-08).
#[derive(Debug, Clone)]
pub struct OverviewData {
    pub overview: TableOverview,
    pub remote: Option<RemoteConnectionInfo>,
    pub capabilities: Capabilities,
}

#[async_trait::async_trait]
pub trait LanceBackend: Send + Sync + 'static {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<SchemaMetadata>;

    async fn indexes(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<IndexList>;

    async fn versions(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> BackendResult<VersionList>;

    async fn scan(
        &self,
        request: ScanRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<TableRows>;

    async fn search(
        &self,
        request: SearchRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<SearchRows>;

    /// One page of rows; see [`PageRequest`].
    async fn page(
        &self,
        request: PageRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<PageRows> {
        let _ = (request, cancellation);
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            String::new(),
        ))
    }

    /// Plan evidence for `target` (see [`sqlly_lance::LanceAdapter::explain`]).
    /// `analyze` runs the query once; callers ask for it only on an explicit
    /// user action.
    async fn explain(
        &self,
        target: ExplainTarget,
        analyze: bool,
        cancellation: CancellationToken,
    ) -> BackendResult<PlanEvidence> {
        let _ = (target, analyze, cancellation);
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            String::new(),
        ))
    }

    /// Embeds a typed Search question with the model the vector column
    /// records. The vector is checked against the model's dimensions.
    async fn embed_question(
        &self,
        settings: super::query_input_model::EmbedderSettings,
        text: String,
        cancellation: CancellationToken,
    ) -> BackendResult<Vec<f32>> {
        if cancellation.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let (vector, _local) = super::retrieval_backend::embed_text(&settings, &text).await?;
        if cancellation.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        checked_question_vector(vector, settings.model.dimensions)
    }

    /// The cells of one row with list values spelled out in full, for vectors
    /// loaded on demand. `request` selects exactly that row.
    async fn full_row(
        &self,
        request: PageRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<Vec<CellValue>> {
        let _ = (request, cancellation);
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            String::new(),
        ))
    }

    /// Runs one read-only aggregate statement over the table registered as
    /// [`PAGE_RELATION`] and returns its first row (column summaries).
    async fn summary_query(
        &self,
        table: &str,
        version: Option<u64>,
        sql: String,
        cancellation: CancellationToken,
    ) -> BackendResult<TableRows> {
        let _ = (table, version, sql, cancellation);
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            String::new(),
        ))
    }

    async fn overview(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<OverviewData> {
        let _ = (table, version, cancellation);
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            String::new(),
        ))
    }

    async fn refs(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> BackendResult<DatasetRefs> {
        let _ = (table, cancellation);
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            String::new(),
        ))
    }
}

#[derive(Clone)]
pub struct NativeLanceBackend {
    profile: Arc<ConnectionProfile>,
    /// A tag or branch checkout: every read goes through a read-only adapter
    /// pinned to it, and per-request versions are ignored.
    reference: Option<(String, RefSelector)>,
    /// Cached base read-only adapter opened for `profile`.
    base_adapter: Arc<tokio::sync::Mutex<Option<LanceAdapter>>>,
    /// Cached checkout adapter when `reference` is set.
    checkout_adapter: Arc<tokio::sync::Mutex<Option<LanceAdapter>>>,
}

impl NativeLanceBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self {
            profile: Arc::new(profile),
            reference: None,
            base_adapter: Arc::new(tokio::sync::Mutex::new(None)),
            checkout_adapter: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    /// Reads `table` at a tag or branch instead of the main branch.
    pub fn at_reference(profile: ConnectionProfile, table: String, reference: RefSelector) -> Self {
        Self {
            profile: Arc::new(profile),
            reference: Some((table, reference)),
            base_adapter: Arc::new(tokio::sync::Mutex::new(None)),
            checkout_adapter: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    async fn open_base(&self, cancellation: &CancellationToken) -> BackendResult<LanceAdapter> {
        if cancellation.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let mut slot = self.base_adapter.lock().await;
        if let Some(adapter) = slot.as_ref() {
            return Ok(adapter.clone());
        }
        let client = open_client_cancellable(self.profile.as_ref(), cancellation.clone())
            .await
            .map_err(BackendError::from_studio)?;
        if cancellation.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let adapter = client.adapter().clone();
        *slot = Some(adapter.clone());
        Ok(adapter)
    }

    /// The adapter reads go through: the connection's own, or the read-only
    /// checkout of the pinned reference.
    async fn reader(&self, cancellation: &CancellationToken) -> BackendResult<LanceAdapter> {
        let Some((table, reference)) = &self.reference else {
            return self.open_base(cancellation).await;
        };
        if cancellation.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let mut slot = self.checkout_adapter.lock().await;
        if let Some(adapter) = slot.as_ref() {
            return Ok(adapter.clone());
        }
        let base = self.open_base(cancellation).await?;
        let checkout = base
            .checkout_ref(table, reference.clone(), cancellation)
            .await
            .map_err(BackendError::from_lance)?;
        let adapter = checkout.adapter;
        *slot = Some(adapter.clone());
        Ok(adapter)
    }

    /// A checkout is already pinned; asking it for a main-branch version
    /// number would read the wrong history.
    fn pinned(&self, version: Option<u64>) -> Option<u64> {
        if self.reference.is_some() {
            None
        } else {
            version
        }
    }
}

#[async_trait::async_trait]
impl LanceBackend for NativeLanceBackend {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<SchemaMetadata> {
        let adapter = self.reader(&cancellation).await?;
        adapter
            .schema(table, self.pinned(version), &cancellation)
            .await
            .map_err(BackendError::from_lance)
    }

    async fn indexes(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<IndexList> {
        let adapter = self.reader(&cancellation).await?;
        adapter
            .indexes(table, self.pinned(version), &cancellation)
            .await
            .map_err(BackendError::from_lance)
    }

    async fn versions(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> BackendResult<VersionList> {
        let adapter = self.reader(&cancellation).await?;
        adapter
            .versions(table, &cancellation)
            .await
            .map_err(BackendError::from_lance)
    }

    async fn scan(
        &self,
        request: ScanRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<TableRows> {
        let mut request = request;
        request.version = self.pinned(request.version);
        let adapter = self.reader(&cancellation).await?;
        let result = adapter
            .scan(request.clone(), cancellation.clone())
            .await
            .map_err(BackendError::from_lance)?;
        collect_table(result, request.limit, &cancellation).await
    }

    async fn search(
        &self,
        request: SearchRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<SearchRows> {
        let started = Instant::now();
        let mut request = request;
        request.version = self.pinned(request.version);
        let adapter = self.reader(&cancellation).await?;
        let result = adapter
            .search(request.clone(), cancellation.clone())
            .await
            .map_err(BackendError::from_lance)?;
        let provenance = result.provenance.clone();
        let table = collect_table(result, request.k, &cancellation).await?;
        Ok(SearchRows {
            table,
            provenance,
            elapsed_ms: started.elapsed().as_millis(),
        })
    }

    async fn page(
        &self,
        request: PageRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<PageRows> {
        let started = Instant::now();
        let adapter = self.reader(&cancellation).await?;
        let limit = request.limit;
        let table = if request.uses_sql() {
            let result = adapter
                .execute_sql(
                    page_sql(&request, self.pinned(request.version)),
                    cancellation.clone(),
                )
                .await
                .map_err(BackendError::from_lance)?;
            collect_table(result, limit, &cancellation).await?
        } else {
            let mut scan = ScanRequest::new(request.table.clone());
            scan.version = self.pinned(request.version);
            scan.projection = request.projection.clone();
            scan.limit = limit;
            scan.offset = request.offset;
            let result = adapter
                .scan(scan, cancellation.clone())
                .await
                .map_err(BackendError::from_lance)?;
            collect_table(result, limit, &cancellation).await?
        };
        Ok(PageRows {
            table,
            elapsed_ms: started.elapsed().as_millis(),
        })
    }

    async fn explain(
        &self,
        target: ExplainTarget,
        analyze: bool,
        cancellation: CancellationToken,
    ) -> BackendResult<PlanEvidence> {
        let target = match target {
            ExplainTarget::Scan(mut scan) => {
                scan.version = self.pinned(scan.version);
                ExplainTarget::Scan(scan)
            }
            ExplainTarget::Search(mut search) => {
                search.version = self.pinned(search.version);
                ExplainTarget::Search(search)
            }
            ExplainTarget::Sql(mut sql) => {
                for table in &mut sql.tables {
                    table.version = self.pinned(table.version);
                }
                ExplainTarget::Sql(sql)
            }
        };
        let request = if analyze {
            ExplainRequest::analyze(target)
        } else {
            ExplainRequest::plan(target)
        };
        let adapter = self.reader(&cancellation).await?;
        adapter
            .explain(request, &cancellation)
            .await
            .map_err(BackendError::from_lance)
    }

    async fn full_row(
        &self,
        request: PageRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<Vec<CellValue>> {
        let adapter = self.reader(&cancellation).await?;
        let mut stream = if request.uses_sql() {
            adapter
                .execute_sql(
                    page_sql(&request, self.pinned(request.version)),
                    cancellation.clone(),
                )
                .await
                .map_err(BackendError::from_lance)?
                .stream
        } else {
            let mut scan = ScanRequest::new(request.table.clone());
            scan.version = self.pinned(request.version);
            scan.projection = request.projection.clone();
            scan.limit = 1;
            scan.offset = request.offset;
            adapter
                .scan(scan, cancellation.clone())
                .await
                .map_err(BackendError::from_lance)?
                .stream
        };
        let mut found: Option<Vec<CellValue>> = None;
        while let Some(batch) = stream.next().await {
            if cancellation.is_cancelled() {
                return Err(BackendError::cancelled());
            }
            let batch = batch.map_err(BackendError::from_lance)?;
            if batch.num_rows() == 0 {
                continue;
            }
            // A key lookup reads one row past the first so a key that is
            // not unique is reported instead of loading an arbitrary row.
            if (found.is_some() || batch.num_rows() > 1)
                && let Some(key) = &request.key
            {
                return Err(key_not_unique(key));
            }
            if found.is_none() {
                found = Some(
                    batch
                        .columns()
                        .iter()
                        .map(|column| arrow::full_cell_value(column.as_ref(), 0))
                        .collect(),
                );
            }
            if request.key.is_none() {
                break;
            }
        }
        match (found, &request.key) {
            (Some(values), _) => Ok(values),
            (None, Some(key)) => Err(key_missing(key)),
            (None, None) => Err(BackendError::new(LanceErrorKind::Unknown, String::new())),
        }
    }

    async fn summary_query(
        &self,
        table: &str,
        version: Option<u64>,
        sql: String,
        cancellation: CancellationToken,
    ) -> BackendResult<TableRows> {
        let adapter = self.reader(&cancellation).await?;
        let request = SqlRequest::new(
            sql,
            vec![SqlTable {
                table: table.to_string(),
                alias: Some(PAGE_RELATION.to_string()),
                version: self.pinned(version),
            }],
        );
        let result = adapter
            .execute_sql(request, cancellation.clone())
            .await
            .map_err(BackendError::from_lance)?;
        collect_table(result, SUMMARY_ROW_CAP, &cancellation).await
    }

    async fn overview(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> BackendResult<OverviewData> {
        let adapter = self.reader(&cancellation).await?;
        let overview = adapter
            .describe_table(table, self.pinned(version), &cancellation)
            .await
            .map_err(BackendError::from_lance)?;
        // Reads go through a read-only adapter, whose own capabilities say
        // every write is refused. On a profile that allows writes the
        // Overview describes the connection, so those writes count as
        // available (a tag or branch checkout stays read-only).
        let mut capabilities = adapter.capabilities().clone();
        if self.reference.is_none()
            && self.profile.validate_lance_local_writable().is_empty()
            && crate::mutation_review::direct_write_refusal(&self.profile).is_none()
        {
            capabilities = capabilities.with_profile_writes();
        }
        Ok(OverviewData {
            overview,
            remote: adapter.info().remote.clone(),
            capabilities,
        })
    }

    async fn refs(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> BackendResult<DatasetRefs> {
        // Tags and branches belong to the dataset, not to one checkout.
        let adapter = self.open_base(&cancellation).await?;
        adapter
            .list_refs(table, &cancellation)
            .await
            .map_err(BackendError::from_lance)
    }
}

/// Aggregate statements return one row; anything more is not read.
const SUMMARY_ROW_CAP: usize = 1;

pub(crate) fn key_not_unique(key: &RowKey) -> BackendError {
    BackendError::deferred(
        LanceErrorKind::Failed,
        crate::localization::deferred(
            "lance.data.vector_key_not_unique",
            &[("column_name", &key.column)],
        ),
    )
}

pub(crate) fn key_missing(key: &RowKey) -> BackendError {
    BackendError::deferred(
        LanceErrorKind::Unknown,
        crate::localization::deferred(
            "lance.data.vector_key_missing",
            &[("column_name", &key.column)],
        ),
    )
}

/// What the Data tab's current page reads: the SQL path for a filtered,
/// ordered or keyed page, otherwise a bounded scan.
pub fn page_explain_target(request: &PageRequest) -> ExplainTarget {
    if request.uses_sql() {
        return ExplainTarget::Sql(page_sql(request, request.version));
    }
    let mut scan = ScanRequest::new(request.table.clone());
    scan.version = request.version;
    scan.projection = request.projection.clone();
    scan.limit = request.limit;
    scan.offset = request.offset;
    ExplainTarget::Scan(scan)
}

fn page_sql(request: &PageRequest, version: Option<u64>) -> SqlRequest {
    SqlRequest::new(
        request.sql(),
        vec![SqlTable {
            table: request.table.clone(),
            alias: Some(PAGE_RELATION.to_string()),
            version,
        }],
    )
}

async fn collect_table<P: QueryProvenance>(
    result: sqlly_lance::QueryResult<P>,
    row_cap: usize,
    cancellation: &CancellationToken,
) -> BackendResult<TableRows> {
    let resolved_version = result
        .provenance
        .resolved_version()
        .ok_or_else(|| BackendError::new(LanceErrorKind::Unknown, String::new()))?;
    let columns = result
        .schema
        .fields()
        .iter()
        .map(|field| arrow::result_column(field))
        .collect();
    let mut stream = result.stream;
    let mut rows = Vec::new();
    while rows.len() < row_cap {
        if cancellation.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let Some(batch) = stream.next().await else {
            break;
        };
        let batch = batch.map_err(BackendError::from_lance)?;
        for row in 0..batch.num_rows() {
            if rows.len() == row_cap {
                break;
            }
            if cancellation.is_cancelled() {
                return Err(BackendError::cancelled());
            }
            rows.push(arrow::row_values(&batch, row));
        }
    }
    Ok(TableRows {
        columns,
        rows,
        resolved_version,
    })
}

trait QueryProvenance {
    fn resolved_version(&self) -> Option<u64>;
}

impl QueryProvenance for sqlly_lance::RunProvenance {
    fn resolved_version(&self) -> Option<u64> {
        self.tables.first().map(|table| table.version)
    }
}

impl QueryProvenance for sqlly_lance::SqlProvenance {
    fn resolved_version(&self) -> Option<u64> {
        self.run.resolved_version()
    }
}

impl QueryProvenance for SearchProvenance {
    fn resolved_version(&self) -> Option<u64> {
        self.run.resolved_version()
    }
}

/// Refuses an embedded question whose length or values the vector column
/// cannot take.
pub fn checked_question_vector(vector: Vec<f32>, dimensions: usize) -> BackendResult<Vec<f32>> {
    if vector.len() != dimensions {
        return Err(BackendError::new(
            LanceErrorKind::Failed,
            format!(
                "the question vector has {} dimensions; the model declares {dimensions}",
                vector.len()
            ),
        ));
    }
    if let Some(index) = vector.iter().position(|value| !value.is_finite()) {
        return Err(BackendError::new(
            LanceErrorKind::Failed,
            format!("the question vector has a non-finite value at index {index}"),
        ));
    }
    Ok(vector)
}

#[cfg(test)]
#[path = "backend_fake.rs"]
pub mod fake;

#[cfg(test)]
mod error_tests {
    use super::*;

    #[test]
    fn read_denials_and_server_managed_operations_are_not_plain_failures() {
        let denied = BackendError::from_lance(LanceError::PermissionDenied {
            operation: "explain query plan",
            reason: "no read grant".into(),
        });
        assert_eq!(denied.kind, LanceErrorKind::PermissionDenied);
        assert!(denied.message.contains("no read grant"));
        let managed = BackendError::from_lance(LanceError::ServerManaged {
            operation: "compact",
            reason: "managed".into(),
        });
        assert_eq!(managed.kind, LanceErrorKind::Unsupported);
    }
}
