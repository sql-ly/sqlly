//! The services of a keyed session. Each one asks the gate before it does
//! anything and leaves out of its answer what the key may not see.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseSummary, ObjectKind, StudioError, StudioResult,
};
use sqlly_intel::metadata::insert_columns::InsertColumn;
use sqlly_intel::metadata::{MetadataQuery, ObjectPropertiesSpec};
use tokio::sync::mpsc;

use super::gate::AgentGate;
use super::key::AgentScope;
use super::sql_scope::{Catalog, CatalogObject};
use crate::Services;
use crate::connection::ConnectionManager;
use crate::intellisense::procedures::ProcedureParameter;
use crate::metadata::{
    BulkColumnRow, DatasetVersionNode, ForeignKeyRow, MetadataNode, MetadataService, PrimaryKeyRow,
};
use crate::query::{QueryEvent, QueryExecutor, QueryHandle, RunFailure};

pub(super) fn wrap(gate: Arc<AgentGate>, services: Services) -> Services {
    let Services {
        connections,
        intellisense,
        queries,
        catalog,
        metadata,
        admin_tools,
        row_editing,
    } = services;
    Services {
        connections: Arc::new(ScopedConnections {
            gate: gate.clone(),
            inner: connections,
        }),
        intellisense,
        queries: Arc::new(ScopedQueries {
            gate: gate.clone(),
            inner: queries,
            metadata: metadata.clone(),
        }),
        catalog,
        metadata: Arc::new(ScopedMetadata {
            gate,
            inner: metadata,
        }),
        admin_tools,
        row_editing,
    }
}

/// Reads as the refusal alone, which is how the host tells a refusal from a
/// failure.
fn denied(why: String) -> StudioError {
    StudioError::PermissionDeniedMessage(why.into())
}

struct ScopedConnections {
    gate: Arc<AgentGate>,
    inner: Arc<dyn ConnectionManager>,
}

#[async_trait]
impl ConnectionManager for ScopedConnections {
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        self.gate
            .open(profile, profile.database.as_deref())
            .map_err(denied)?;
        self.inner.test_connection(profile).await
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        let key = self.gate.current().map_err(denied)?;
        if !key.scope.allows_connection(profile.id.0) {
            return Err(denied(
                "refused: this agent key may not use this connection".into(),
            ));
        }
        let mut found = self.inner.list_databases(profile).await?;
        found.retain(|database| key.scope.allows_database(&database.name));
        Ok(found)
    }
}

struct ScopedQueries {
    gate: Arc<AgentGate>,
    inner: Arc<dyn QueryExecutor>,
    metadata: Arc<dyn MetadataService>,
}

impl ScopedQueries {
    async fn admit(&self, profile: &ConnectionProfile, sql: &str) -> StudioResult<String> {
        self.gate
            .admit_query(self.metadata.as_ref(), profile, sql)
            .await
            .map_err(denied)
    }

    /// Pass the answer on while counting its rows, and end it when the key
    /// stops being good.
    fn watched(&self, mut handle: QueryHandle) -> QueryHandle {
        const EVERY: Duration = Duration::from_secs(1);
        let (send, events) = mpsc::channel(16);
        let gate = self.gate.clone();
        let inner = self.inner.clone();
        let task_id = handle.task_id.clone();
        tokio::spawn(async move {
            let mut uncounted = 0u64;
            let mut seen = 0u64;
            let mut checked = Instant::now();
            let mut ended = false;
            loop {
                let event = tokio::select! {
                    event = handle.events.recv() => event,
                    () = send.closed() => None,
                };
                let Some(event) = event else { break };
                match &event {
                    QueryEvent::ResultSet { .. } => seen = 0,
                    QueryEvent::Rows { rows, .. } => {
                        uncounted += rows.len() as u64;
                        seen += rows.len() as u64;
                    }
                    // Counts from the start of the result set, rows already
                    // delivered included.
                    QueryEvent::RowsProgress {
                        rows_seen: total, ..
                    }
                    | QueryEvent::SpillWindow {
                        rows_available: total,
                        ..
                    } => {
                        let total = *total as u64;
                        uncounted += total.saturating_sub(seen);
                        seen = seen.max(total);
                    }
                    QueryEvent::Completed { .. }
                    | QueryEvent::Cancelled
                    | QueryEvent::Error { .. } => ended = true,
                    _ => {}
                }
                if ended || checked.elapsed() >= EVERY {
                    checked = Instant::now();
                    if let Err(message) = gate.add_rows(std::mem::take(&mut uncounted)) {
                        if !ended {
                            let _ = inner.cancel(&handle.task_id).await;
                        }
                        let _ = send.send(QueryEvent::Error { message }).await;
                        return;
                    }
                }
                if send.send(event).await.is_err() || ended {
                    break;
                }
            }
            if !ended {
                let _ = inner.cancel(&handle.task_id).await;
                let _ = gate.add_rows(uncounted);
            }
        });
        QueryHandle { task_id, events }
    }
}

const NO_SESSIONS: &str = "refused: an agent key cannot open transactions or script sessions";

#[async_trait]
impl QueryExecutor for ScopedQueries {
    fn run_failure(&self, task_id: &str) -> Option<RunFailure> {
        self.inner.run_failure(task_id)
    }

    fn leaves_transaction_open(&self, profile: &ConnectionProfile, session: &str) -> bool {
        self.inner.leaves_transaction_open(profile, session)
    }

    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let sql = self.admit(profile, sql).await?;
        let handle = self.inner.execute(profile, &sql, row_buffer).await?;
        Ok(self.watched(handle))
    }

    async fn execute_in_session(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let sql = self.admit(profile, sql).await?;
        let handle = self
            .inner
            .execute_in_session(profile, session, &sql, row_buffer)
            .await?;
        Ok(self.watched(handle))
    }

    async fn execute_full_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let sql = self.admit(profile, sql).await?;
        let handle = self
            .inner
            .execute_full_values(profile, session, &sql, row_buffer)
            .await?;
        Ok(self.watched(handle))
    }

    async fn execute_exact_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let sql = self.admit(profile, sql).await?;
        let handle = self
            .inner
            .execute_exact_values(profile, session, &sql, row_buffer)
            .await?;
        Ok(self.watched(handle))
    }

    async fn execute_for_grid(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let sql = self.admit(profile, sql).await?;
        let handle = self
            .inner
            .execute_for_grid(profile, session, &sql, row_buffer)
            .await?;
        Ok(self.watched(handle))
    }

    fn evict_profile(&self, profile: &ConnectionProfile) {
        self.inner.evict_profile(profile);
    }

    fn close_sessions(&self, prefix: &str) {
        self.inner.close_sessions(prefix);
    }

    fn closable_session(&self, name: &str) -> String {
        self.inner.closable_session(name)
    }

    async fn open_script_session(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: bool,
    ) -> StudioResult<bool> {
        Err(denied(NO_SESSIONS.into()))
    }

    async fn cancel(&self, task_id: &str) -> StudioResult<()> {
        self.inner.cancel(task_id).await
    }
}

struct ScopedMetadata {
    gate: Arc<AgentGate>,
    inner: Arc<dyn MetadataService>,
}

/// What a key that is limited to some objects sees of a database.
struct View {
    scope: AgentScope,
    catalog: Arc<Catalog>,
}

impl View {
    /// An object without a schema is allowed when every one of that name is.
    fn objects(&self, schema: Option<&str>, name: &str) -> Vec<&CatalogObject> {
        self.catalog.find(schema.filter(|s| !s.is_empty()), name)
    }

    fn table(&self, schema: Option<&str>, name: &str) -> bool {
        let found = self.objects(schema, name);
        !found.is_empty()
            && found
                .iter()
                .all(|object| self.catalog.allows(&self.scope, object))
    }

    fn column(&self, schema: &str, table: &str, column: &str) -> bool {
        self.table(Some(schema), table)
            && self
                .objects(Some(schema), table)
                .iter()
                .all(|object| self.catalog.shows(&self.scope, object, column))
    }

    /// Whether a name or detail speaks about a hidden column of the table.
    fn tells(&self, schema: &str, table: &str, node: &MetadataNode) -> bool {
        let text = format!(
            "{} {}",
            node.name,
            node.detail.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        self.objects(Some(schema), table).iter().any(|object| {
            object.columns.iter().any(|column| {
                !self.catalog.shows(&self.scope, object, column)
                    && text.contains(&column.to_lowercase())
            })
        })
    }

    /// Routines, types and the like, which column rules do not reach: the
    /// name may be known when a table of that name could be, and no more.
    fn named_only(&self, nodes: Vec<MetadataNode>) -> Vec<MetadataNode> {
        nodes
            .into_iter()
            .filter(|node| {
                self.scope
                    .allows_table(node.schema.as_deref().unwrap_or_default(), &node.name)
            })
            .map(|mut node| {
                node.detail = None;
                node
            })
            .collect()
    }
}

impl ScopedMetadata {
    /// `None` when the key is not limited to some objects.
    async fn view(
        &self,
        profile: &ConnectionProfile,
        database: &str,
    ) -> StudioResult<Option<View>> {
        let key = self.gate.open(profile, Some(database)).map_err(denied)?;
        if !key.scope.restricts_objects() {
            return Ok(None);
        }
        let catalog = self
            .gate
            .catalog(self.inner.as_ref(), profile, database)
            .await
            .map_err(denied)?;
        Ok(Some(View {
            scope: key.scope,
            catalog,
        }))
    }

    async fn tables(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        found: StudioResult<Vec<MetadataNode>>,
    ) -> StudioResult<Vec<MetadataNode>> {
        let view = self.view(profile, database).await?;
        let mut found = found?;
        if let Some(view) = view {
            found.retain(|node| view.table(node.schema.as_deref(), &node.name));
        }
        Ok(found)
    }

    async fn others(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        found: StudioResult<Vec<MetadataNode>>,
    ) -> StudioResult<Vec<MetadataNode>> {
        let view = self.view(profile, database).await?;
        let found = found?;
        Ok(match view {
            Some(view) => view.named_only(found),
            None => found,
        })
    }

    /// Indexes, constraints and the like of one table.
    async fn parts(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        table: &str,
        found: StudioResult<Vec<MetadataNode>>,
    ) -> StudioResult<Vec<MetadataNode>> {
        let view = self.view(profile, database).await?;
        let mut found = found?;
        if let Some(view) = view {
            if !view.table(Some(schema), table) {
                return Err(no_table(table));
            }
            found.retain(|node| !view.tells(schema, table, node));
        }
        Ok(found)
    }

    async fn need_table(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        table: &str,
    ) -> StudioResult<Option<View>> {
        let view = self.view(profile, database).await?;
        match view {
            Some(view) if !view.table(Some(schema), table) => Err(no_table(table)),
            view => Ok(view),
        }
    }
}

fn no_table(name: &str) -> StudioError {
    denied(format!(
        "refused: {name} does not exist or this agent key may not read it"
    ))
}

#[async_trait]
impl MetadataService for ScopedMetadata {
    async fn list_schemas(
        &self,
        profile: &ConnectionProfile,
        database: &str,
    ) -> StudioResult<Vec<String>> {
        let view = self.view(profile, database).await?;
        let mut found = self.inner.list_schemas(profile, database).await?;
        if let Some(view) = view {
            found.retain(|schema| shows_schema(&view, schema));
        }
        Ok(found)
    }

    async fn list_schemas_with_counts(
        &self,
        profile: &ConnectionProfile,
        database: &str,
    ) -> StudioResult<Vec<(String, Option<u64>)>> {
        let view = self.view(profile, database).await?;
        let found = self
            .inner
            .list_schemas_with_counts(profile, database)
            .await?;
        Ok(match view {
            // The count would tell how many tables are hidden.
            Some(view) => found
                .into_iter()
                .filter(|(schema, _)| shows_schema(&view, schema))
                .map(|(schema, _)| (schema, None))
                .collect(),
            None => found,
        })
    }

    async fn list_tables(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self.inner.list_tables(profile, database, schema).await;
        self.tables(profile, database, found).await
    }

    async fn list_views(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self.inner.list_views(profile, database, schema).await;
        self.tables(profile, database, found).await
    }

    async fn list_materialized_views(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self
            .inner
            .list_materialized_views(profile, database, schema)
            .await;
        self.tables(profile, database, found).await
    }

    async fn list_external_tables(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self
            .inner
            .list_external_tables(profile, database, schema)
            .await;
        self.tables(profile, database, found).await
    }

    async fn list_programmable_objects(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self
            .inner
            .list_programmable_objects(profile, database, schema)
            .await;
        self.others(profile, database, found).await
    }

    async fn list_columns(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        object: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        let view = self.need_table(profile, database, schema, object).await?;
        let mut found = self
            .inner
            .list_columns(profile, database, schema, object)
            .await?;
        if let Some(view) = view {
            found.retain(|node| {
                view.column(schema, object, &node.name) && !view.tells(schema, object, node)
            });
        }
        Ok(found)
    }

    async fn list_all_columns(
        &self,
        profile: &ConnectionProfile,
        database: &str,
    ) -> StudioResult<Vec<BulkColumnRow>> {
        let view = self.view(profile, database).await?;
        let mut found = self.inner.list_all_columns(profile, database).await?;
        if let Some(view) = view {
            found.retain(|row| view.column(&row.schema, &row.object, &row.column));
        }
        Ok(found)
    }

    async fn list_foreign_keys(
        &self,
        profile: &ConnectionProfile,
        database: &str,
    ) -> StudioResult<Vec<ForeignKeyRow>> {
        let view = self.view(profile, database).await?;
        let mut found = self.inner.list_foreign_keys(profile, database).await?;
        if let Some(view) = view {
            found.retain(|key| {
                view.column(&key.from_schema, &key.from_table, &key.from_column)
                    && view.column(&key.to_schema, &key.to_table, &key.to_column)
            });
        }
        Ok(found)
    }

    async fn list_primary_keys(
        &self,
        profile: &ConnectionProfile,
        database: &str,
    ) -> StudioResult<Vec<PrimaryKeyRow>> {
        let view = self.view(profile, database).await?;
        let mut found = self.inner.list_primary_keys(profile, database).await?;
        if let Some(view) = view {
            found.retain(|key| view.column(&key.schema, &key.table, &key.column));
        }
        Ok(found)
    }

    async fn list_insert_columns(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        table: &str,
    ) -> StudioResult<Vec<InsertColumn>> {
        let view = self.need_table(profile, database, schema, table).await?;
        let mut found = self
            .inner
            .list_insert_columns(profile, database, schema, table)
            .await?;
        if let Some(view) = view {
            found.retain(|column| view.column(schema, table, &column.name));
        }
        Ok(found)
    }

    async fn list_procedure_parameters(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        object: &str,
    ) -> StudioResult<Vec<ProcedureParameter>> {
        if let Some(view) = self.view(profile, database).await?
            && !view.scope.allows_table(schema, object)
        {
            return Err(no_table(object));
        }
        self.inner
            .list_procedure_parameters(profile, database, schema, object)
            .await
    }

    async fn list_indexes(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        table: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.need_table(profile, database, schema, table).await?;
        let found = self
            .inner
            .list_indexes(profile, database, schema, table)
            .await;
        self.parts(profile, database, schema, table, found).await
    }

    async fn list_dataset_versions(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        table: &str,
    ) -> StudioResult<Vec<DatasetVersionNode>> {
        let view = self.need_table(profile, database, schema, table).await?;
        let mut found = self
            .inner
            .list_dataset_versions(profile, database, schema, table)
            .await?;
        if view.is_some() {
            for version in &mut found {
                version.metadata.clear();
            }
        }
        Ok(found)
    }

    async fn list_triggers(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        table: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.need_table(profile, database, schema, table).await?;
        let found = self
            .inner
            .list_triggers(profile, database, schema, table)
            .await;
        self.parts(profile, database, schema, table, found).await
    }

    async fn list_constraints(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        table: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.need_table(profile, database, schema, table).await?;
        let found = self
            .inner
            .list_constraints(profile, database, schema, table)
            .await;
        self.parts(profile, database, schema, table, found).await
    }

    async fn list_statistics(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        table: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.need_table(profile, database, schema, table).await?;
        let found = self
            .inner
            .list_statistics(profile, database, schema, table)
            .await;
        self.parts(profile, database, schema, table, found).await
    }

    async fn list_types(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self.inner.list_types(profile, database, schema).await;
        self.others(profile, database, found).await
    }

    async fn list_database_triggers(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self
            .inner
            .list_database_triggers(profile, database, schema)
            .await;
        self.others(profile, database, found).await
    }

    async fn list_sequences(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self.inner.list_sequences(profile, database, schema).await;
        self.others(profile, database, found).await
    }

    async fn list_synonyms(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self.inner.list_synonyms(profile, database, schema).await;
        self.others(profile, database, found).await
    }

    async fn list_extensions(
        &self,
        profile: &ConnectionProfile,
        database: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        self.inner.list_extensions(profile, database).await
    }

    async fn list_available_extensions(
        &self,
        profile: &ConnectionProfile,
        database: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        self.inner
            .list_available_extensions(profile, database)
            .await
    }

    async fn list_events(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self.inner.list_events(profile, database, schema).await;
        self.others(profile, database, found).await
    }

    async fn list_packages(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        self.gate.open(profile, Some(database)).map_err(denied)?;
        let found = self.inner.list_packages(profile, database, schema).await;
        self.others(profile, database, found).await
    }

    async fn object_definition_text(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        query: &MetadataQuery,
    ) -> StudioResult<Option<String>> {
        if self.view(profile, database).await?.is_some() {
            let MetadataQuery::ObjectDefinition { schema, object } = query else {
                return Err(denied(
                    "refused: this definition is not available to an agent key that is limited to some tables"
                        .into(),
                ));
            };
            self.gate
                .sees_whole(self.inner.as_ref(), profile, database, schema, object)
                .await
                .map_err(denied)?;
        }
        self.inner
            .object_definition_text(profile, database, query)
            .await
    }

    async fn run_metadata_query(
        &self,
        profile: &ConnectionProfile,
        database: &str,
        query: &MetadataQuery,
    ) -> StudioResult<Vec<Vec<CellValue>>> {
        if self.view(profile, database).await?.is_some() {
            return Err(denied(
                "refused: server details are not available to an agent key that is limited to some tables"
                    .into(),
            ));
        }
        self.inner
            .run_metadata_query(profile, database, query)
            .await
    }

    fn object_properties(
        &self,
        kind: ObjectKind,
        schema: Option<&str>,
        name: &str,
    ) -> StudioResult<ObjectPropertiesSpec> {
        self.inner.object_properties(kind, schema, name)
    }
}

fn shows_schema(view: &View, schema: &str) -> bool {
    view.catalog
        .objects
        .iter()
        .any(|o| o.schema.eq_ignore_ascii_case(schema) && view.catalog.allows(&view.scope, o))
}
