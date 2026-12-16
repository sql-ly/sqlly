use std::sync::Arc;

use arrow::datatypes::SchemaRef;
use futures::StreamExt;
use sqlly_core::{
    ConnectionProfile, DatabaseSummary, DatabaseType, EventBus, RowSender, StudioError,
    StudioResult,
};
use sqlly_lance::{
    BackendKind, BatchStream, CapabilityKind, CapabilityState, ConnectionInfo,
    ConnectionKind as LanceConnectionKind, LanceAdapter, LanceError, MAX_SQL_TABLES, SqlRequest,
    SqlTable, TablePageRequest,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::driver::{QueryStreamer, SqlTransport};
use crate::lance::arrow::{BatchRowConverter, result_column};

#[derive(Clone)]
pub struct LanceClient {
    adapter: LanceAdapter,
    cancellation: CancellationToken,
    cached_sql_tables: Arc<Mutex<Option<Vec<SqlTable>>>>,
}

impl std::fmt::Debug for LanceClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LanceClient")
            .field("info", self.adapter.info())
            .finish_non_exhaustive()
    }
}

impl LanceClient {
    fn new(adapter: LanceAdapter, cancellation: CancellationToken) -> Self {
        Self {
            adapter,
            cancellation,
            cached_sql_tables: Arc::new(Mutex::new(None)),
        }
    }

    pub fn adapter(&self) -> &LanceAdapter {
        &self.adapter
    }
}

pub fn cancel_handle(client: &LanceClient) -> CancellationToken {
    client.cancellation.clone()
}

pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<LanceClient> {
    open_client_cancellable(profile, CancellationToken::new()).await
}

/// [`open_client`] with a caller-owned token, so a slow cloud connect or
/// listing can be cancelled before the client exists. The client keeps the
/// token: [`cancel_handle`] cancels the same work.
pub async fn open_client_cancellable(
    profile: &ConnectionProfile,
    cancellation: CancellationToken,
) -> StudioResult<LanceClient> {
    if !profile.database_type.is_lance() {
        return Err(StudioError::InvalidProfile(
            "Lance transport requires a Lance or LanceDB profile".into(),
        ));
    }
    if profile.lance_remote.is_some() {
        let request = crate::lance::remote::open_request(profile)?;
        let adapter = LanceAdapter::open_remote(request, &cancellation)
            .await
            .map_err(crate::lance::remote::map_remote_error)?;
        return Ok(LanceClient::new(adapter, cancellation));
    }
    // A local profile with the explicit write opt-in opens too: this client
    // only reads (SQL stays SELECT-only), and writes go through the separately
    // validated writable path.
    let validation = profile.validate_lance();
    if !validation.is_empty() {
        return Err(StudioError::InvalidProfile(validation.join("; ")));
    }
    let kind = match profile.database_type {
        DatabaseType::Lance => LanceConnectionKind::RawLance,
        DatabaseType::LanceDb => LanceConnectionKind::EmbeddedLanceDb,
        _ => unreachable!(),
    };
    let adapter = LanceAdapter::open_with_kind(&profile.server, kind, &cancellation)
        .await
        .map_err(map_open_error)?;
    Ok(LanceClient::new(adapter, cancellation))
}

pub async fn execute_on_client(
    client: &LanceClient,
    sql: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    if let Some(capability) = client.adapter.capabilities().get(CapabilityKind::SqlSelect)
        && capability.state != CapabilityState::Supported
    {
        return Err(StudioError::CapabilityNotSupported(
            capability
                .reason
                .clone()
                .unwrap_or_else(|| "SQL is not available on this connection".into()),
        ));
    }
    let (tables, from_cache) = sql_tables(client).await?;
    let result = match client
        .adapter
        .execute_sql(
            SqlRequest::new(sql, tables.clone()),
            client.cancellation.clone(),
        )
        .await
    {
        Ok(result) => result,
        Err(error @ (LanceError::UnknownTable { .. } | LanceError::UnsafeSql { .. }))
            if from_cache =>
        {
            // A table may have been added or dropped since the cached listing;
            // refresh once and retry only when the discovered table set changed.
            let fresh = fetch_sql_tables(client).await?;
            if fresh != tables {
                *client.cached_sql_tables.lock().await = Some(fresh.clone());
                client
                    .adapter
                    .execute_sql(SqlRequest::new(sql, fresh), client.cancellation.clone())
                    .await
                    .map_err(|retry_error| map_query_error_for(&client.adapter, retry_error))?
            } else {
                return Err(map_query_error_for(&client.adapter, error));
            }
        }
        Err(error) => return Err(map_query_error_for(&client.adapter, error)),
    };
    stream_batches(
        &client.adapter,
        result.schema,
        result.stream,
        events,
        rows_tx,
    )
    .await
}

/// Derives the single table name exposed by a [`BackendKind::RawLance`]
/// connection from its [`ConnectionInfo`] without a redundant `list_tables`
/// call. Returns `None` for embedded LanceDB connections or unexpected paths
/// so callers can fall back to `list_tables`.
fn raw_table_name_from_info(info: &ConnectionInfo) -> Option<String> {
    if info.backend != BackendKind::RawLance {
        return None;
    }
    if let Some(remote) = &info.remote {
        let (_, rest) = remote.location.uri().split_once("://")?;
        let (_, path) = rest.split_once('/')?;
        let segment = path.rsplit('/').next()?;
        let stem_len = segment.len().checked_sub(".lance".len())?;
        if stem_len > 0 && segment.to_ascii_lowercase().ends_with(".lance") {
            return Some(segment[..stem_len].to_owned());
        }
        return None;
    }
    if !info
        .path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lance"))
    {
        return None;
    }
    info.path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(ToOwned::to_owned)
}

async fn sql_tables(client: &LanceClient) -> StudioResult<(Vec<SqlTable>, bool)> {
    if let Some(name) = raw_table_name_from_info(client.adapter.info()) {
        if client.cancellation.is_cancelled() {
            return Err(StudioError::QueryCancelled);
        }
        return Ok((vec![SqlTable::new(name)], false));
    }
    if let Some(cached) = client.cached_sql_tables.lock().await.clone() {
        return Ok((cached, true));
    }
    let tables = fetch_sql_tables(client).await?;
    *client.cached_sql_tables.lock().await = Some(tables.clone());
    Ok((tables, false))
}

async fn fetch_sql_tables(client: &LanceClient) -> StudioResult<Vec<SqlTable>> {
    let mut tables = Vec::new();
    let mut start_after = None;
    loop {
        let page = client
            .adapter
            .list_tables(
                TablePageRequest {
                    limit: MAX_SQL_TABLES as u32 + 1,
                    start_after: start_after.clone(),
                },
                &client.cancellation,
            )
            .await
            .map_err(|error| map_query_error_for(&client.adapter, error))?;
        tables.extend(
            page.tables
                .into_iter()
                .map(|table| SqlTable::new(table.name)),
        );
        if tables.len() > MAX_SQL_TABLES || page.next_cursor.is_some() {
            return Err(StudioError::InvalidInput(format!(
                "one DataFusion session is limited to {MAX_SQL_TABLES} Lance tables"
            )));
        }
        start_after = page.next_cursor;
        if start_after.is_none() {
            return Ok(tables);
        }
    }
}

const STREAM_CHUNK_ROWS: usize = 8192;

fn convert_batch_range(
    batch: &arrow::array::RecordBatch,
    start: usize,
    end: usize,
) -> Vec<Vec<sqlly_core::CellValue>> {
    let converter = BatchRowConverter::new(batch);
    let mut rows = Vec::with_capacity(end - start);
    for row in start..end {
        rows.push(converter.row(row));
    }
    rows
}

async fn stream_batches(
    adapter: &LanceAdapter,
    schema: SchemaRef,
    mut batches: BatchStream,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    streamer
        .begin_result_set(
            schema
                .fields()
                .iter()
                .map(|field| result_column(field))
                .collect(),
        )
        .await?;
    while let Some(batch) = batches.next().await {
        let batch = batch.map_err(|error| map_query_error_for(adapter, error))?;
        let total_rows = batch.num_rows();
        let mut offset = 0;
        while offset < total_rows {
            let end = (offset + STREAM_CHUNK_ROWS).min(total_rows);
            // Convert synchronously so `BatchRowConverter` (whose `ArrayFormatter`
            // is `!Send`) is never held across an `.await` point.
            let rows = convert_batch_range(&batch, offset, end);
            for cells in rows {
                if !streamer.push_row(cells).await? {
                    return Ok(());
                }
            }
            offset = end;
        }
        streamer.flush_now().await;
    }
    streamer.finish().await
}

#[derive(Clone, Default)]
pub struct LanceTransport;

#[async_trait::async_trait]
impl SqlTransport for LanceTransport {
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        let client = open_client(profile).await?;
        let info = client.adapter.info();
        // Remote opens already verify access via a bounded listing or dataset
        // load, and local raw opens already load the dataset manifest. Only a
        // local embedded LanceDB directory needs a lightweight listing probe.
        if info.remote.is_none() && info.backend == BackendKind::EmbeddedLanceDb {
            client
                .adapter
                .list_tables(
                    TablePageRequest {
                        limit: 1,
                        start_after: None,
                    },
                    &client.cancellation,
                )
                .await
                .map_err(map_open_error)?;
        }
        Ok(())
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        self.test_connection(profile).await?;
        Ok(vec![DatabaseSummary {
            name: "main".into(),
            state: "ONLINE".into(),
            compatibility_level: None,
        }])
    }

    async fn execute_query(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        events: &EventBus,
        rows_tx: Option<&RowSender>,
    ) -> StudioResult<()> {
        let client = open_client(profile).await?;
        execute_on_client(&client, sql, events, rows_tx).await
    }
}

fn map_open_error(error: LanceError) -> StudioError {
    match error {
        LanceError::Cancelled => StudioError::QueryCancelled,
        LanceError::InvalidPath { .. } => StudioError::InvalidProfile(error.to_string()),
        other => StudioError::Connection(other.to_string()),
    }
}

/// [`map_query_error`] for a live client: cloud adapters report the whole
/// error chain with their credentials and signed-URL tokens removed.
fn map_query_error_for(adapter: &LanceAdapter, error: LanceError) -> StudioError {
    if adapter.info().remote.is_none() {
        return map_query_error(error);
    }
    let message = adapter.describe_error(&error);
    match map_query_error(error) {
        StudioError::QueryCancelled => StudioError::QueryCancelled,
        StudioError::InvalidProfile(_) => StudioError::InvalidProfile(message),
        StudioError::CapabilityNotSupported(_) => StudioError::CapabilityNotSupported(message),
        StudioError::InvalidInput(_) => StudioError::InvalidInput(message),
        _ => StudioError::QueryExecution(message),
    }
}

fn map_query_error(error: LanceError) -> StudioError {
    match error {
        LanceError::Cancelled => StudioError::QueryCancelled,
        LanceError::InvalidPath { .. } => StudioError::InvalidProfile(error.to_string()),
        LanceError::UnsupportedOperation { .. } | LanceError::UnsafeSql { .. } => {
            StudioError::CapabilityNotSupported(error.to_string())
        }
        LanceError::InvalidInput { .. }
        | LanceError::UnknownTable { .. }
        | LanceError::UnknownColumn { .. }
        | LanceError::NonFiniteVector { .. }
        | LanceError::VectorDimension { .. } => StudioError::InvalidInput(error.to_string()),
        other => StudioError::QueryExecution(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    #[tokio::test]
    async fn non_lance_profiles_are_rejected_before_any_io() {
        let mut profile = ConnectionProfile::sql_login(
            "server",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "secret".into(),
            },
        );
        profile.database_type = DatabaseType::SqlServer;
        let error = open_client(&profile).await.unwrap_err();
        assert!(matches!(error, StudioError::InvalidProfile(_)));
    }

    #[tokio::test]
    async fn local_profiles_open_read_only_or_with_the_explicit_write_opt_in() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_str().unwrap();
        let mut profile =
            ConnectionProfile::lance_local("db", path, DatabaseType::LanceDb).unwrap();
        open_client(&profile)
            .await
            .expect("read-only default opens");

        profile.block_all_but_select = false;
        profile.enforce_read_only = false;
        let client = open_client(&profile)
            .await
            .expect("an explicitly writable local profile opens");
        // The query client stays the read-only adapter either way; writes
        // need the separately validated writable path.
        let mutations = client
            .adapter()
            .capabilities()
            .get(CapabilityKind::Mutations)
            .map(|capability| capability.state);
        assert!(mutations.is_some_and(|state| state != CapabilityState::Supported));

        profile.port = 1433;
        assert!(matches!(
            open_client(&profile).await,
            Err(StudioError::InvalidProfile(_))
        ));
    }

    #[test]
    fn cancellation_keeps_its_terminal_query_semantics() {
        assert!(matches!(
            map_query_error(LanceError::Cancelled),
            StudioError::QueryCancelled
        ));
    }

    #[test]
    fn raw_table_name_from_info_extracts_local_and_remote_dataset_stems() {
        use sqlly_lance::remote::{
            EffectivePrincipal, RemoteConnectionInfo, RemoteVerification, parse_remote_uri,
        };
        use std::path::PathBuf;

        let principal = EffectivePrincipal {
            source: "Ambient".into(),
            identity: None,
        };

        let local_raw = ConnectionInfo {
            backend: BackendKind::RawLance,
            path: PathBuf::from("/tmp/datasets/items.lance"),
            remote: None,
        };
        assert_eq!(
            raw_table_name_from_info(&local_raw).as_deref(),
            Some("items")
        );

        let local_embedded = ConnectionInfo {
            backend: BackendKind::EmbeddedLanceDb,
            path: PathBuf::from("/tmp/datasets/items.lance"),
            remote: None,
        };
        assert_eq!(raw_table_name_from_info(&local_embedded), None);

        let remote_raw = ConnectionInfo {
            backend: BackendKind::RawLance,
            path: PathBuf::from("s3://bucket/dir/Events.LANCE"),
            remote: Some(RemoteConnectionInfo {
                location: parse_remote_uri("s3://bucket/dir/Events.LANCE").unwrap(),
                region: None,
                endpoint: None,
                principal: principal.clone(),
                server: None,
                verification: RemoteVerification::Verified,
            }),
        };
        assert_eq!(
            raw_table_name_from_info(&remote_raw).as_deref(),
            Some("Events")
        );

        let bucket_named_lance = ConnectionInfo {
            backend: BackendKind::RawLance,
            path: PathBuf::from("s3://bucket.lance"),
            remote: Some(RemoteConnectionInfo {
                location: parse_remote_uri("s3://bucket.lance").unwrap(),
                region: None,
                endpoint: None,
                principal,
                server: None,
                verification: RemoteVerification::Verified,
            }),
        };
        assert_eq!(raw_table_name_from_info(&bucket_named_lance), None);
    }

    #[tokio::test]
    async fn test_connection_and_repeated_sql_queries_succeed_on_embedded_lancedb() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_str().unwrap();
        let profile = ConnectionProfile::lance_local("db", path, DatabaseType::LanceDb).unwrap();
        LanceTransport.test_connection(&profile).await.unwrap();

        let client = open_client(&profile).await.unwrap();
        let events = EventBus::new(16);
        let _rx = events.subscribe();
        // First query populates the client's table cache; second reuses it.
        execute_on_client(&client, "SELECT 1 AS v", &events, None)
            .await
            .unwrap();
        assert!(client.cached_sql_tables.lock().await.is_some());
        execute_on_client(&client, "SELECT 2 AS v", &events, None)
            .await
            .unwrap();
    }
}
