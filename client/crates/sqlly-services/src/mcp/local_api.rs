//! Reads for the local API (`sqlly-cli api`). They follow the rules agents
//! follow: the same connection policy, table rules, tenant filter, masking,
//! rate limit and activity log. What differs is the shape: typed values, more
//! rows than one answer may hold, and names that are never joined into text.

use serde::Serialize;
use serde_json::Value;
use sqlly_core::{CellValue, DatabaseType, ObjectKind, StudioError};
use sqlly_intel::query::safety::explain_read_only_refusal;
use sqlly_lang::sqlmodel::Dialect;
use uuid::Uuid;

use super::host::{
    McpExecControl, McpHost, Purpose, cell_to_string, check_read_only, default_schema,
};
use super::pii::{is_sensitive_column, mask_value};
use super::policy::MAX_ROWS_HARD_CAP;
use super::rate_limit::RateClass;
use super::rules::MASKED;
use super::table_policy::{Place, TablePolicy, TableRules};
use crate::intellisense::{CompletionState, build_completion_state};
use crate::masking::{mask_error_values_on, table_column_is_masked};
use crate::metadata::MetadataNode;
use crate::query::{CellLimits, QueryEvent, take_spilled_rows};

/// Rows one query may keep, whatever the caller asks for.
pub const MAX_READ_ROWS: usize = 10_000;
/// Text one query may keep. Reading stops here even below the row limit.
pub const MAX_READ_BYTES: usize = 32 * 1024 * 1024;

const CANCELLED: &str = "Request cancelled by client.";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadColumn {
    pub name: String,
    pub data_type: String,
    /// At least one value was replaced because a rule hides it.
    pub masked: bool,
}

/// The first result set of a query, already masked.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadRows {
    pub connection_id: Uuid,
    pub columns: Vec<ReadColumn>,
    pub rows: Vec<Vec<Value>>,
    /// Why the rows are not the whole result: `row_limit` or `size_limit`.
    pub truncated: Option<&'static str>,
    /// Long values that arrived cut to a preview.
    pub shortened_values: usize,
    pub bytes: usize,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchemaObject {
    pub schema: Option<String>,
    pub name: String,
    pub kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchemaObjects {
    pub database: String,
    pub total: usize,
    pub objects: Vec<SchemaObject>,
    /// Kinds that could not be listed, and why.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchemaColumn {
    pub name: String,
    /// The type and nullability as SQLly shows them, such as `int, nullable`.
    pub detail: Option<String>,
    pub masked: bool,
}

/// What decides which objects an editor may be told about right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorScope {
    pub connection_id: Uuid,
    pub database: String,
    pub engine: DatabaseType,
    pub tables: TablePolicy,
}

impl EditorScope {
    fn rules(&self) -> TableRules {
        TableRules {
            policy: self.tables.clone(),
            place: Place::of(self.engine, Some(&self.database)),
        }
    }
}

/// The schema completion and checks work from.
pub struct EditorSchema {
    pub scope: EditorScope,
    pub state: CompletionState,
    pub default_schema: String,
}

impl EditorSchema {
    /// `(schema, object, columns)` for name checks, the connection's own
    /// schema first: the checker resolves bare names in the first one it sees.
    pub fn tables(&self) -> Vec<(String, String, Vec<String>)> {
        let mut out: Vec<_> = self
            .state
            .catalog
            .objects
            .iter()
            .filter(|object| {
                matches!(
                    object.kind,
                    ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView
                )
            })
            .map(|object| {
                (
                    object.schema.clone().unwrap_or_default(),
                    object.name.clone(),
                    object.columns.clone(),
                )
            })
            .collect();
        out.sort_by_cached_key(|(schema, name, _)| {
            (
                !schema.eq_ignore_ascii_case(&self.default_schema),
                schema.clone(),
                name.clone(),
            )
        });
        out
    }
}

/// Remove everything the table rules hide.
fn restrict(state: &mut CompletionState, tables: &TableRules) {
    if tables.is_empty() {
        return;
    }
    let catalog = &mut state.catalog;
    catalog
        .schemas
        .retain(|schema| tables.allows_schema(schema));
    catalog
        .objects
        .retain(|object| tables.allows_table(object.schema.as_deref(), &object.name));
    for object in &mut catalog.objects {
        object
            .foreign_keys
            .retain(|key| tables.allows_table(Some(&key.target_schema), &key.target_table));
    }
    state
        .procedures
        .retain(|procedure| tables.allows_table(Some(&procedure.schema), &procedure.name));
    // The model still names the hidden objects.
    state.snapshot = Default::default();
}

/// JSON for one cell. Whole numbers a JavaScript reader would round, and
/// numbers JSON has no form for, are sent as text.
fn cell_to_json(cell: &CellValue) -> Value {
    const EXACT: i64 = 9_007_199_254_740_991;
    match cell {
        CellValue::Null => Value::Null,
        CellValue::Bool(value) => Value::Bool(*value),
        CellValue::I64(value) if (-EXACT..=EXACT).contains(value) => Value::from(*value),
        CellValue::F64(value) if value.is_finite() => Value::from(*value),
        other => Value::String(cell_to_string(other)),
    }
}

/// What a cell takes in memory, roughly. An empty text is not free: a wide
/// result of them would otherwise pass every limit.
fn cell_size(cell: &CellValue) -> usize {
    match cell {
        CellValue::String(text) => text.len() + 24,
        CellValue::Bytes(bytes) => bytes.len() + 24,
        _ => 16,
    }
}

/// Whether the executor cut this value to a preview. It says so only after
/// the batch, which is too late when reading stops inside one. A text may end
/// up to three bytes early, at a character boundary.
fn looks_cut(cell: &CellValue) -> bool {
    let kept = CellLimits::default().preview_bytes;
    match cell {
        CellValue::String(text) => (kept - 3..=kept).contains(&text.len()),
        CellValue::Bytes(bytes) => bytes.len() == kept,
        _ => false,
    }
}

/// An address without the credentials some engines let people write into it.
pub fn public_address(address: &str) -> String {
    let Some((scheme, rest)) = address.split_once("://") else {
        return address.to_string();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    let host = authority.rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}{path}")
}

impl McpHost {
    /// The largest page one answer may hold.
    pub fn page_limit(&self) -> usize {
        self.load_policy().max_rows.clamp(1, MAX_ROWS_HARD_CAP)
    }

    /// Checks that `connection` may be used now, without opening it.
    pub fn editor_scope(
        &self,
        connection: &str,
        database: Option<&str>,
    ) -> Result<EditorScope, String> {
        let (profile, database) =
            self.resolve_runtime_profile(connection, database, Purpose::Open)?;
        let policy = self.load_policy();
        Ok(EditorScope {
            connection_id: profile.id.0,
            database,
            engine: profile.database_type,
            tables: self.effective_table_policy(&policy, profile.id.0),
        })
    }

    pub async fn editor_schema(
        &self,
        connection: &str,
        database: Option<&str>,
    ) -> Result<EditorSchema, String> {
        self.audited("api_schema", Some(connection), database, None, async {
            self.check_rate_limit(RateClass::Query)?;
            let scope = self.editor_scope(connection, database)?;
            let session = self.session(connection, database)?;
            let mut state = build_completion_state(
                self.services().metadata.as_ref(),
                &session.profile,
                &session.database,
                false,
            )
            .await
            .map_err(|error| error.to_string())?;
            restrict(&mut state, &scope.rules());
            let count = state.catalog.objects.len();
            Ok((
                EditorSchema {
                    default_schema: default_schema(&session.profile),
                    scope,
                    state,
                },
                Some(count),
            ))
        })
        .await
    }

    pub async fn schema_objects(
        &self,
        connection: &str,
        database: Option<&str>,
        schema: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<SchemaObjects, String> {
        self.audited("api_objects", Some(connection), database, None, async {
            self.check_rate_limit(RateClass::Query)?;
            let session = self.session(connection, database)?;
            let metadata = &self.services().metadata;
            let (profile, database) = (&session.profile, session.database.as_str());
            let mut notes = Vec::new();
            let mut objects: Vec<SchemaObject> = Vec::new();
            let mut add = |nodes: Vec<MetadataNode>, kind: &'static str| {
                for node in nodes {
                    if session
                        .tables
                        .allows_table(node.schema.as_deref(), &node.name)
                    {
                        objects.push(SchemaObject {
                            schema: node.schema,
                            name: node.name,
                            kind,
                        });
                    }
                }
            };
            let tables = metadata
                .list_tables(profile, database, schema)
                .await
                .map_err(|error| error.to_string())?;
            add(tables, "table");
            // Before plain views: some engines list these there as well, and
            // the first entry for a name is kept.
            match metadata
                .list_materialized_views(profile, database, schema)
                .await
            {
                Ok(nodes) => add(nodes, "materialized_view"),
                Err(StudioError::NotImplemented(_)) => {}
                Err(error) => notes.push(format!("Materialized views were not listed: {error}")),
            }
            match metadata.list_views(profile, database, schema).await {
                Ok(nodes) => add(nodes, "view"),
                Err(StudioError::NotImplemented(_)) => {}
                Err(error) => notes.push(format!("Views were not listed: {error}")),
            }
            objects.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
            objects.dedup_by(|next, kept| next.schema == kept.schema && next.name == kept.name);
            let total = objects.len();
            let objects = objects.into_iter().skip(offset).take(limit).collect();
            Ok((
                SchemaObjects {
                    database: session.database.clone(),
                    total,
                    objects,
                    notes,
                },
                Some(total),
            ))
        })
        .await
    }

    pub async fn schema_columns(
        &self,
        connection: &str,
        database: Option<&str>,
        schema: Option<&str>,
        object: &str,
    ) -> Result<Vec<SchemaColumn>, String> {
        self.audited("api_columns", Some(connection), database, None, async {
            self.check_rate_limit(RateClass::Query)?;
            let session = self.session(connection, database)?;
            // SQLite looks a table up by its name alone, so another schema here
            // would pass the table rules and still reach the table.
            let one_schema = session.profile.database_type.family() == Dialect::Sqlite;
            let schema = schema
                .filter(|_| !one_schema)
                .map(str::to_string)
                .unwrap_or_else(|| default_schema(&session.profile));
            // SQL Server and MySQL ignore spaces at the end when they compare.
            let bare = object.trim_end();
            if !session.tables.allows_table(Some(schema.trim_end()), bare) {
                return Err(format!(
                    "refused: table `{object}` is denied by the MCP table policy"
                ));
            }
            // A view goes by what it reads, which takes the database to tell.
            let place = schema.trim_end();
            let full = match place {
                "" => bare.to_string(),
                _ => format!("{place}.{bare}"),
            };
            self.check_table_allowed(&session.tables, &session.profile, &full)
                .await?;
            let columns: Vec<SchemaColumn> = self
                .services()
                .metadata
                .list_columns(&session.profile, &session.database, &schema, object)
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(|node| SchemaColumn {
                    masked: table_column_is_masked(
                        &session.masking,
                        &session.profile.masking,
                        Some(schema.trim_end()).filter(|schema| !schema.is_empty()),
                        bare,
                        &node.name,
                    ) || (session.pii.enabled
                        && is_sensitive_column(&node.name, &session.pii)),
                    name: node.name,
                    detail: node.detail,
                })
                .collect();
            let count = columns.len();
            Ok((columns, Some(count)))
        })
        .await
    }

    /// Run one read and keep its first result set, masked, up to `max_rows`.
    pub async fn read_rows(
        &self,
        connection: &str,
        database: Option<&str>,
        sql: &str,
        max_rows: usize,
        control: &McpExecControl,
    ) -> Result<ReadRows, String> {
        self.audited("api_query", Some(connection), database, Some(sql), async {
            if control.is_cancelled() {
                return Err(CANCELLED.to_string());
            }
            self.check_rate_limit(RateClass::Query)?;
            let session = self.session(connection, database)?;
            // The database enforces read-only on top of the checks here;
            // `session` already limits the profile to SELECT.
            let mut profile = session.profile.clone();
            profile.enforce_read_only = true;
            check_read_only(&profile, sql)?;
            self.check_sql_tables_allowed(&session.tables, &profile, sql)
                .await?;
            let mut notes = Box::pin(self.tenant_notes(&profile, sql)).await?;
            sqlly_intel::query::safety::check_connection_policy_for(&profile, sql)
                .map_err(|error| format!("refused: {error}"))?;
            self.run_guard(&profile, sql).await?;
            crate::cloud_auth::warehouse::refuse_to_wake(&profile)
                .await
                .map_err(|error| error.to_string())?;

            let explain = |message: String| {
                let message = mask_error_values_on(
                    profile.database_type,
                    &session.masking,
                    &profile.masking,
                    sql,
                    &message,
                );
                match explain_read_only_refusal(profile.database_type, &message) {
                    Some(reason) => format!("refused: {reason}"),
                    None => message,
                }
            };
            let queries = &self.services().queries;
            let handle = tokio::select! {
                biased;
                _ = control.cancel.cancelled() => return Err(CANCELLED.to_string()),
                handle = queries.execute(&profile, sql, 256) => {
                    handle.map_err(|error| explain(error.to_string()))?
                }
            };
            let task_id = handle.task_id.clone();
            let mut events = handle.events;
            let max_rows = max_rows.clamp(1, MAX_READ_ROWS);
            let mut columns = Vec::new();
            let mut cells: Vec<Vec<CellValue>> = Vec::new();
            let mut bytes = 0usize;
            let mut shortened_values = 0usize;
            let mut truncated = None;
            let mut more_sets = false;
            let mut complete = false;
            'read: loop {
                let event = tokio::select! {
                    biased;
                    _ = control.cancel.cancelled() => {
                        let _ = queries.cancel(&task_id).await;
                        return Err(CANCELLED.to_string());
                    }
                    event = events.recv() => event,
                };
                let Some(event) = event else { break };
                match event {
                    QueryEvent::ResultSet {
                        index: 0,
                        columns: found,
                    } => columns = found,
                    // Rows of the first set can still follow: the start of a
                    // set overtakes rows that wait on their own channel.
                    QueryEvent::ResultSet { .. } => more_sets = true,
                    QueryEvent::Rows { index: 0, rows } => {
                        let batch = cells.len();
                        for row in rows {
                            let size: usize = row.iter().map(cell_size).sum();
                            if cells.len() >= max_rows {
                                truncated = Some("row_limit");
                            } else if bytes + size > MAX_READ_BYTES {
                                truncated = Some("size_limit");
                            }
                            if truncated.is_some() {
                                shortened_values += cells[batch..]
                                    .iter()
                                    .flatten()
                                    .filter(|cell| looks_cut(cell))
                                    .count();
                                break 'read;
                            }
                            bytes += size;
                            cells.push(row);
                        }
                    }
                    // Rows arrive in order, so the first set is whole.
                    QueryEvent::Rows { .. } => {
                        more_sets = true;
                        break;
                    }
                    QueryEvent::TruncatedCells { index: 0, cells } => {
                        shortened_values += cells.len();
                    }
                    // The executor kept the rest of the rows in a file.
                    QueryEvent::SpillWindow { index: 0, .. }
                    | QueryEvent::RowsProgress { index: 0, .. } => {
                        truncated = Some("size_limit");
                        break;
                    }
                    QueryEvent::SpillManifest { manifest } => {
                        for set in &manifest.result_sets {
                            let _ = take_spilled_rows(set);
                        }
                        truncated = Some("size_limit");
                    }
                    QueryEvent::Error { message } => return Err(explain(message)),
                    QueryEvent::Cancelled => return Err(CANCELLED.to_string()),
                    QueryEvent::Completed { .. } => {
                        complete = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !complete {
                let _ = queries.cancel(&task_id).await;
                if truncated.is_none() && !more_sets {
                    return Err(
                        "the result ended before the server said it was complete".to_string()
                    );
                }
            }
            drop(events);
            if more_sets {
                notes.push("Only the first result set is returned.".to_string());
            }

            let names: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
            let hidden = self.hidden_columns(&profile, sql, &names).await;
            let mut masked = vec![false; names.len()];
            let rows: Vec<Vec<Value>> = cells
                .iter()
                .map(|row| {
                    row.iter()
                        .enumerate()
                        .map(|(at, cell)| {
                            if matches!(cell, CellValue::Null) {
                                return Value::Null;
                            }
                            // A value with no known column is hidden too.
                            let shown = if hidden.get(at) == Some(&false) {
                                let (text, changed) = mask_value(
                                    &cell_to_string(cell),
                                    names.get(at).map(String::as_str),
                                    &session.pii,
                                );
                                if !changed {
                                    return cell_to_json(cell);
                                }
                                text
                            } else {
                                MASKED.to_string()
                            };
                            if let Some(flag) = masked.get_mut(at) {
                                *flag = true;
                            }
                            Value::String(shown)
                        })
                        .collect()
                })
                .collect();
            let columns = columns
                .into_iter()
                .zip(masked)
                .map(|(column, masked)| ReadColumn {
                    name: column.name,
                    data_type: column.data_type,
                    masked,
                })
                .collect();
            let count = rows.len();
            Ok((
                ReadRows {
                    connection_id: profile.id.0,
                    columns,
                    rows,
                    truncated,
                    shortened_values,
                    bytes,
                    notes,
                },
                Some(count),
            ))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::intellisense::{CompletionCatalog, CompletionObject, FkRelation};

    #[test]
    fn a_number_javascript_would_round_is_sent_as_text() {
        assert_eq!(cell_to_json(&CellValue::I64(42)), Value::from(42));
        assert_eq!(
            cell_to_json(&CellValue::I64(9_007_199_254_740_993)),
            Value::from("9007199254740993")
        );
        assert_eq!(
            cell_to_json(&CellValue::I64(i64::MIN)),
            Value::from("-9223372036854775808")
        );
        assert_eq!(cell_to_json(&CellValue::F64(f64::NAN)), Value::from("NaN"));
        assert_eq!(cell_to_json(&CellValue::Null), Value::Null);
        assert_eq!(
            cell_to_json(&CellValue::String("NULL".into())),
            Value::from("NULL")
        );
    }

    #[test]
    fn empty_and_binary_values_count_towards_the_size_limit() {
        assert!(cell_size(&CellValue::String(String::new())) > 0);
        assert!(cell_size(&CellValue::Bytes(vec![0; 5_000])) > 5_000);
    }

    #[test]
    fn an_address_never_carries_its_credentials() {
        for (address, shown) in [
            ("db.example.com", "db.example.com"),
            ("/tmp/a@b?c.db", "/tmp/a@b?c.db"),
            (
                "libsql://db.turso.io?authToken=marker",
                "libsql://db.turso.io",
            ),
            (
                "https://user:p@ss@host:8443/path?password=marker#marker",
                "https://host:8443/path",
            ),
        ] {
            assert_eq!(public_address(address), shown);
        }
    }

    #[test]
    fn hidden_tables_are_not_offered_or_pointed_at() {
        let mut orders = CompletionObject::table("sales", "orders", vec!["id".into()]);
        orders.foreign_keys.push(FkRelation {
            column: "person".into(),
            target_schema: "hr".into(),
            target_table: "people".into(),
            target_column: "id".into(),
            constraint: None,
        });
        let mut state = CompletionState {
            catalog: CompletionCatalog {
                schemas: vec!["sales".into(), "hr".into()],
                objects: vec![
                    orders,
                    CompletionObject::table("hr", "people", vec!["salary".into()]),
                ],
                ..Default::default()
            },
            ..Default::default()
        };
        restrict(
            &mut state,
            &TableRules {
                policy: TablePolicy {
                    deny: vec!["hr.*".into()],
                    ..TablePolicy::default()
                },
                ..TableRules::default()
            },
        );
        assert_eq!(state.catalog.schemas, ["sales"]);
        assert_eq!(state.catalog.objects.len(), 1);
        assert!(state.catalog.objects[0].foreign_keys.is_empty());
    }

    #[test]
    fn bare_names_resolve_in_the_default_schema_first() {
        let schema = EditorSchema {
            scope: EditorScope {
                connection_id: Uuid::nil(),
                database: "app".into(),
                engine: DatabaseType::Postgres,
                tables: TablePolicy::default(),
            },
            state: CompletionState {
                catalog: CompletionCatalog {
                    objects: vec![
                        CompletionObject::table("audit", "log", vec![]),
                        CompletionObject::table("public", "users", vec![]),
                    ],
                    ..Default::default()
                },
                ..Default::default()
            },
            default_schema: "public".into(),
        };
        let names: Vec<String> = schema.tables().into_iter().map(|table| table.1).collect();
        assert_eq!(names, ["users", "log"]);
    }

    /// Real DuckDB answers. The statements put the marker together themselves,
    /// so it does not count as text of the caller.
    #[tokio::test]
    async fn a_masked_value_leaves_neither_in_a_row_nor_in_an_error() {
        use std::sync::Arc;

        use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef};

        use crate::mcp::audit::AuditRecord;
        use crate::mcp::host::{AuditSink, PolicySource, StoreSource};
        use crate::mcp::policy::McpPolicy;
        use crate::mcp::store_view::StoreView;

        struct Given(ConnectionProfile);
        impl StoreSource for Given {
            fn load(&self) -> Result<StoreView, String> {
                Ok(StoreView {
                    profiles: vec![self.0.clone()],
                    ..StoreView::default()
                })
            }
        }
        impl PolicySource for Given {
            fn load(&self) -> McpPolicy {
                McpPolicy::default()
            }
        }
        impl AuditSink for Given {
            fn record(&self, _: AuditRecord) {}
        }

        const ROWS: &str =
            "SELECT password, city FROM (SELECT 'hunt' || 'er2' AS password, 'Oslo' AS city) s";
        const ERROR: &str =
            "SELECT CAST(password AS INTEGER) AS n FROM (SELECT 'hunt' || 'er2' AS password) s";
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("shop.duckdb");
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        };
        let path = file.to_string_lossy();
        let mut profile = ConnectionProfile::sql_login("shop", path.as_ref(), "", secret);
        profile.name = "shop".into();
        profile.database_type = DatabaseType::DuckDb;
        let given = Arc::new(Given(profile));
        let host = McpHost::with_audit(crate::Services::new(), given.clone(), given.clone(), given);
        let control = McpExecControl::default();
        // DuckDB names the database after the file.
        let db = Some("shop");

        let read = host.read_rows("shop", db, ROWS, 10, &control).await;
        let read = format!("{:?}", read.unwrap().rows);
        assert!(read.contains("Oslo") && !read.contains("hunter2"), "{read}");
        let tool = host.run_readonly_query("shop", db, ROWS, None, None).await;
        let tool = tool.unwrap().text;
        assert!(tool.contains("Oslo") && !tool.contains("hunter2"), "{tool}");

        let read = host.read_rows("shop", db, ERROR, 10, &control).await;
        let tool = host.run_readonly_query("shop", db, ERROR, None, None).await;
        for said in [read.err(), tool.map(|out| out.text).err()] {
            let said = said.expect("the text is no number");
            assert!(said.contains("convert"), "not from the server: {said}");
            assert!(!said.contains("hunter2"), "{said}");
        }
    }
}
