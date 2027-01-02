//! Live metadata + query executor backing for agent read-only tools.

use std::sync::Arc;

use async_trait::async_trait;
use sqlly_ai::catalog::{AgentToolHost, MAX_CELL_CHARS};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_intel::query::safety::classify_select_only_for;
use sqlly_lang::sqlmodel::DatabaseType;

use crate::masking::{
    MASKED, MaskingRules, columns_for_ai_on, mask_error_values_on, table_column_is_masked,
    why_all_is_masked,
};
use crate::mcp::table_access::TableAccess;
use crate::mcp::table_catalog::{stays_inside, table_stays_inside};
use crate::metadata::{MetadataNode, MetadataService};
use crate::query::{QueryEvent, QueryExecutor};

const MAX_LIST_TABLE_LINES: usize = 400;

/// Executes the four built-in agent tools against real services. Whatever it
/// returns goes to a model, so values of masked columns never leave it.
pub struct ServicesToolHost {
    profile: ConnectionProfile,
    masking: MaskingRules,
    metadata: Arc<dyn MetadataService>,
    queries: Arc<dyn QueryExecutor>,
    lists: Option<TableAccess>,
}

impl ServicesToolHost {
    /// `profile` carries the connection's own masks, `masking` the rules for
    /// every connection.
    pub fn new(
        profile: ConnectionProfile,
        masking: MaskingRules,
        metadata: Arc<dyn MetadataService>,
        queries: Arc<dyn QueryExecutor>,
    ) -> Self {
        Self {
            profile,
            masking,
            metadata,
            queries,
            lists: None,
        }
    }

    /// Let the model reach only what the table lists allow. The MCP server
    /// checks each call itself before it comes here.
    pub fn with_table_lists(mut self, lists: TableAccess) -> Self {
        self.lists = Some(lists);
        self
    }

    async fn check_table(&self, table: &str) -> Result<(), String> {
        table_stays_inside(self.metadata.as_ref(), &self.profile, table).await?;
        match &self.lists {
            Some(lists) => lists.check_table(&self.profile, table).await,
            None => Ok(()),
        }
    }

    fn database(&self) -> Result<&str, String> {
        self.profile
            .database
            .as_deref()
            .filter(|db| !db.is_empty())
            .ok_or_else(|| "connect to a database first".to_string())
    }

    fn split_table(table: &str) -> (Option<String>, String) {
        let trimmed = table.trim();
        if let Some((schema, name)) = trimmed.rsplit_once('.') {
            let schema = schema.trim();
            let name = name.trim();
            if !schema.is_empty() && !name.is_empty() {
                return (Some(schema.to_string()), name.to_string());
            }
        }
        (None, trimmed.to_string())
    }

    fn default_schema(&self) -> String {
        match self.profile.database_type {
            DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => "dbo".into(),
            DatabaseType::Postgres => "public".into(),
            DatabaseType::MySql | DatabaseType::MariaDb => self
                .profile
                .database
                .clone()
                .unwrap_or_else(|| "mysql".into()),
            DatabaseType::Sqlite => "main".into(),
            other => other.default_schema().unwrap_or("dbo").to_string(),
        }
    }

    fn quote_table(&self, schema: &str, name: &str) -> String {
        let db = self.profile.database_type;
        format!(
            "{}.{}",
            db.quote_identifier(schema),
            db.quote_identifier(name)
        )
    }

    fn sample_sql(&self, schema: &str, name: &str, limit: usize) -> String {
        let quoted = self.quote_table(schema, name);
        match self.profile.database_type {
            DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => {
                format!("SELECT TOP ({limit}) * FROM {quoted}")
            }
            _ => format!("SELECT * FROM {quoted} LIMIT {limit}"),
        }
    }

    fn window_cell(cell: &CellValue) -> String {
        let text = match cell {
            CellValue::Null => "NULL".into(),
            CellValue::Bool(b) => b.to_string(),
            CellValue::I64(n) => n.to_string(),
            CellValue::F64(n) => n.to_string(),
            CellValue::String(s) => s.clone(),
            CellValue::Bytes(b) => format!("<bytes {}>", b.len()),
        };
        if text.chars().count() > MAX_CELL_CHARS {
            format!("{}…", text.chars().take(MAX_CELL_CHARS).collect::<String>())
        } else {
            text
        }
    }

    /// The profile every agent-composed query runs under: the SELECT-only
    /// parser gate plus the read-only mode the database itself enforces
    /// (read-only transaction always rolled back; `query_only` on SQLite;
    /// rollback wrap plus statement screen on SQL Server). The user's own
    /// profile is left untouched — their editor runs never carry this.
    fn read_only_profile(&self) -> ConnectionProfile {
        let mut profile = self.profile.clone();
        profile.block_all_but_select = true;
        profile.enforce_read_only = true;
        profile
    }

    /// Turn an engine refusal under the read-only mode into the plain message
    /// the tool result should carry; any other error passes through.
    fn explain_error(&self, sql: &str, message: String) -> String {
        let engine = self.profile.database_type;
        // Masked first: a stored value or the statement can hold the words of
        // a refusal.
        let own = &self.profile.masking;
        let message = mask_error_values_on(engine, &self.masking, own, sql, &message);
        sqlly_intel::query::safety::explain_read_only_refusal(engine, &message).unwrap_or(message)
    }

    /// The columns of `sql`'s result whose values must not reach the model.
    async fn hidden_columns(&self, sql: &str, columns: &[String]) -> Vec<bool> {
        let traced = columns_for_ai_on(
            self.profile.database_type,
            &self.masking,
            &self.profile.masking,
            sql,
            columns,
        );
        let may_be_masked = match &traced.tables {
            Some(tables) if traced.hidden != traced.named => {
                self.any_table_has_masked_columns(tables).await
            }
            _ => true,
        };
        traced.hide(may_be_masked)
    }

    /// Whether one of `tables` has a masked column. Assumes so when its
    /// columns cannot be listed.
    async fn any_table_has_masked_columns(&self, tables: &[(Option<String>, String)]) -> bool {
        for (schema, table) in tables {
            let Ok(database) = self.database() else {
                return true;
            };
            let schema = schema.clone().unwrap_or_else(|| self.default_schema());
            let columns = self
                .metadata
                .list_columns(&self.profile, database, &schema, table)
                .await
                .unwrap_or_default();
            let masked = |column: &str| {
                let (rules, own) = (&self.masking, &self.profile.masking);
                table_column_is_masked(rules, own, Some(&schema), table, column)
            };
            if columns.is_empty() || columns.iter().any(|column| masked(&column.name)) {
                return true;
            }
        }
        false
    }

    async fn collect_limited_rows(
        &self,
        sql: &str,
        limit: usize,
    ) -> Result<(Vec<String>, Vec<Vec<String>>, bool), String> {
        let profile = self.read_only_profile();
        // Gate here for a clear early refusal, but hand the driver the RAW
        // SQL: the driver applies the policy (and the read-only wrap) itself,
        // exactly once.
        sqlly_intel::query::safety::check_connection_policy_for(&profile, sql)
            .map_err(|error| error.to_string())?;
        let handle = self
            .queries
            .execute(&profile, sql, 256)
            .await
            .map_err(|error| self.explain_error(sql, error.to_string()))?;
        let task_id = handle.task_id.clone();
        let mut events = handle.events;
        let mut columns: Vec<String> = Vec::new();
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut cancelled = false;
        let mut saw_second_result_set = false;

        loop {
            match events.recv().await.unwrap_or(QueryEvent::Cancelled) {
                QueryEvent::ResultSet {
                    index,
                    columns: cols,
                } => {
                    if index > 0 {
                        saw_second_result_set = true;
                        break;
                    }
                    columns = cols.iter().map(|c| c.name.clone()).collect();
                }
                QueryEvent::Rows { index, rows: batch } => {
                    if index > 0 {
                        saw_second_result_set = true;
                        break;
                    }
                    for row in batch {
                        if rows.len() >= limit {
                            cancelled = true;
                            let _ = self.queries.cancel(&task_id).await;
                            break;
                        }
                        rows.push(row.iter().map(Self::window_cell).collect());
                    }
                    if cancelled {
                        while events.recv().await.is_some() {}
                        break;
                    }
                }
                QueryEvent::Error { message } => {
                    return Err(self.explain_error(sql, message));
                }
                QueryEvent::Completed { .. } => break,
                QueryEvent::Cancelled => {
                    return Err(self.explain_error(sql, crate::query::STOPPED_EARLY.to_string()));
                }
                _ => {}
            }
        }

        Ok((columns, rows, cancelled || saw_second_result_set))
    }

    fn render_pipe_table(columns: &[String], rows: &[Vec<String>], more_available: bool) -> String {
        if columns.is_empty() {
            return "(no columns)".into();
        }
        let mut lines = vec![
            columns
                .iter()
                .map(|c| pipe_cell(c))
                .collect::<Vec<_>>()
                .join(" | "),
        ];
        for row in rows {
            let mut cells: Vec<String> = row.iter().map(|v| pipe_cell(v)).collect();
            while cells.len() < columns.len() {
                cells.push(String::new());
            }
            lines.push(cells.join(" | "));
        }
        let trailer = if more_available {
            format!("({} rows shown, more available)", rows.len())
        } else {
            format!("({} rows shown)", rows.len())
        };
        lines.push(trailer);
        lines.join("\n")
    }
}

/// One pipe-table cell on one line: `|` and line breaks escaped, so a value
/// can never shift the columns after it or start a row of its own.
pub fn pipe_cell(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

/// The name of a table of a semantic model, which may hold dots, without the
/// schema that all of them are listed under.
pub(crate) fn model_table(table: &str) -> &str {
    let table = table.trim();
    let schema = sqlly_intel::semantic_model::MODEL_SCHEMA;
    let own = table.strip_prefix(schema);
    own.and_then(|own| own.strip_prefix('.')).unwrap_or(table)
}

/// The first rows of a table of a semantic model.
pub(crate) fn sample_dax(table: &str, limit: usize) -> String {
    sqlly_intel::semantic_model::answer::preview_query(model_table(table), limit)
}

#[async_trait]
impl AgentToolHost for ServicesToolHost {
    async fn list_tables(&self, schema: Option<&str>) -> Result<String, String> {
        let database = self.database()?;
        let shown = self.lists.as_ref().map(|lists| lists.shown(&self.profile));
        let shown = shown.transpose()?;
        let nodes = self
            .metadata
            .list_tables(&self.profile, database, schema)
            .await
            .map_err(|error| error.to_string())?;
        let mut lines: Vec<String> = nodes
            .iter()
            .filter(|node| {
                let shown = shown.as_ref();
                shown.is_none_or(|shown| shown.table(node.schema.as_deref(), &node.name))
            })
            .map(|MetadataNode { schema, name, .. }| match schema {
                Some(s) => format!("{s}.{name}"),
                None => name.clone(),
            })
            .collect();
        if lines.len() > MAX_LIST_TABLE_LINES {
            let extra = lines.len() - MAX_LIST_TABLE_LINES;
            lines.truncate(MAX_LIST_TABLE_LINES);
            lines.push(format!("… {extra} more; pass a schema to narrow"));
        }
        Ok(lines.join("\n"))
    }

    async fn get_columns(&self, table: &str) -> Result<String, String> {
        let database = self.database()?;
        self.check_table(table).await?;
        let (schema, name) = Self::split_table(table);
        let schema = schema.unwrap_or_else(|| self.default_schema());
        let nodes = self
            .metadata
            .list_columns(&self.profile, database, &schema, &name)
            .await
            .map_err(|error| error.to_string())?;
        Ok(nodes
            .iter()
            .map(|MetadataNode { name, detail, .. }| {
                format!("{name}  {}", detail.as_deref().unwrap_or(""))
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }

    async fn get_sample_rows(&self, table: &str, limit: usize) -> Result<String, String> {
        self.check_table(table).await?;
        let (schema, name) = Self::split_table(table);
        let schema = schema.unwrap_or_else(|| self.default_schema());
        let sql = if self.profile.database_type.is_kql() {
            // A Kusto name may hold dots, so it is taken whole.
            let table = sqlly_intel::metadata::kusto_dialect::kql_name(table.trim());
            format!("{table} | take {limit}")
        } else if self.profile.database_type.is_dax() {
            sample_dax(table, limit)
        } else {
            self.sample_sql(&schema, &name, limit)
        };
        self.run_readonly_query(&sql, limit).await
    }

    async fn run_readonly_query(&self, sql: &str, limit: usize) -> Result<String, String> {
        if self.profile.database_type.is_kql() {
            crate::kusto_agent::check(
                sql,
                self.profile.database.as_deref(),
                crate::kusto_agent::Commands::Refuse,
            )?;
        }
        // Read the SQL the way this connection's engine reads it (every
        // statement it would run, under every lexical reading).
        let classification = classify_select_only_for(self.profile.database_type, sql);
        if !classification.select_only {
            let reason = classification
                .reason
                .unwrap_or_else(|| "not a SELECT".into());
            return Err(format!(
                "refused: {reason}; only SELECT statements may run in agent mode"
            ));
        }
        // Before the lists, whose refusals the app shows as such.
        stays_inside(self.metadata.as_ref(), &self.profile, sql).await?;
        if let Some(lists) = &self.lists {
            lists.check_sql(&self.profile, sql).await?;
        }
        let (columns, mut rows, more) = self.collect_limited_rows(sql, limit).await?;
        let hidden = self.hidden_columns(sql, &columns).await;
        for row in &mut rows {
            for (cell, hidden) in row.iter_mut().zip(&hidden) {
                if *hidden && cell != "NULL" {
                    *cell = MASKED.into();
                }
            }
        }
        let mut rendered = Self::render_pipe_table(&columns, &rows, more);
        if more {
            rendered.push_str("\n(note: only the first result set is shown)");
        }
        let engine = self.profile.database_type;
        if let Some(why) = why_all_is_masked(engine, &self.masking, &self.profile.masking, sql) {
            rendered.push_str(&format!("\n(note: {why})"));
        }
        Ok(rendered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sqlly_core::SecretProvider;
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    struct FakeMetadata {
        tables: Vec<MetadataNode>,
        columns: Vec<MetadataNode>,
    }

    #[async_trait]
    impl MetadataService for FakeMetadata {
        async fn list_schemas(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
        ) -> sqlly_core::StudioResult<Vec<String>> {
            Ok(vec![])
        }

        async fn list_tables(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: Option<&str>,
        ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
            Ok(self.tables.clone())
        }

        async fn list_views(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: Option<&str>,
        ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
            Ok(vec![])
        }

        async fn list_programmable_objects(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: Option<&str>,
        ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
            Ok(vec![])
        }

        // A column called `users.email` is in that table only.
        async fn list_columns(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: &str,
            object: &str,
        ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
            Ok(self
                .columns
                .iter()
                .filter_map(|node| match node.name.split_once('.') {
                    Some((table, name)) => (table == object).then(|| MetadataNode {
                        name: name.to_string(),
                        ..node.clone()
                    }),
                    None => Some(node.clone()),
                })
                .collect())
        }

        async fn list_procedure_parameters(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: &str,
            _object: &str,
        ) -> sqlly_core::StudioResult<Vec<crate::intellisense::procedures::ProcedureParameter>>
        {
            Ok(vec![])
        }

        async fn list_indexes(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: &str,
            _table: &str,
        ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
            Ok(vec![])
        }

        async fn list_triggers(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: &str,
            _table: &str,
        ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
            Ok(vec![])
        }

        async fn list_constraints(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: &str,
            _table: &str,
        ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
            Ok(vec![])
        }

        async fn list_statistics(
            &self,
            _profile: &ConnectionProfile,
            _database: &str,
            _schema: &str,
            _table: &str,
        ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
            Ok(vec![])
        }
    }

    struct FakeQueries {
        executed: Mutex<Vec<String>>,
        cancelled: Mutex<usize>,
        row_count: usize,
    }

    #[async_trait]
    impl QueryExecutor for FakeQueries {
        async fn execute(
            &self,
            _profile: &ConnectionProfile,
            sql: &str,
            _row_buffer: usize,
        ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
            self.executed.lock().unwrap().push(sql.to_string());
            let (tx, rx) = mpsc::channel(16);
            let row_count = self.row_count;
            tokio::spawn(async move {
                let _ = tx
                    .send(QueryEvent::ResultSet {
                        index: 0,
                        columns: vec![sqlly_core::ResultColumn {
                            name: "id".into(),
                            data_type: "int".into(),
                            nullable: true,
                        }],
                    })
                    .await;
                let mut sent = 0usize;
                while sent < row_count {
                    let batch: Vec<Vec<CellValue>> = (0..16.min(row_count - sent))
                        .map(|n| vec![CellValue::I64((sent + n) as i64)])
                        .collect();
                    sent += batch.len();
                    let _ = tx
                        .send(QueryEvent::Rows {
                            index: 0,
                            rows: batch,
                        })
                        .await;
                }
                let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
            });
            Ok(crate::query::QueryHandle {
                task_id: "agent-test".into(),
                events: rx,
            })
        }

        async fn cancel(&self, _task_id: &str) -> sqlly_core::StudioResult<()> {
            *self.cancelled.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn profile(db_type: DatabaseType) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "agent-test",
            "localhost",
            "sa",
            sqlly_core::SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        profile.database = Some("app".into());
        profile.database_type = db_type;
        profile
    }

    #[tokio::test]
    async fn readonly_query_refuses_non_select_without_executing() {
        let host = ServicesToolHost::new(
            profile(DatabaseType::SqlServer),
            MaskingRules::default(),
            Arc::new(FakeMetadata {
                tables: vec![],
                columns: vec![],
            }),
            Arc::new(FakeQueries {
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(0),
                row_count: 0,
            }),
        );
        let err = host
            .run_readonly_query("DELETE FROM t", 10)
            .await
            .unwrap_err();
        assert!(err.contains("refused"));
    }

    /// Records the profile each run was handed; emits one row, or a terminal
    /// error when `error` is set.
    struct ProfileCapture {
        profiles: Mutex<Vec<ConnectionProfile>>,
        executed: Mutex<Vec<String>>,
        error: Option<String>,
    }

    #[async_trait]
    impl QueryExecutor for ProfileCapture {
        async fn execute(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            _row_buffer: usize,
        ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
            self.profiles.lock().unwrap().push(profile.clone());
            self.executed.lock().unwrap().push(sql.to_string());
            let (tx, rx) = mpsc::channel(4);
            let error = self.error.clone();
            tokio::spawn(async move {
                match error {
                    Some(message) => {
                        let _ = tx.send(QueryEvent::Error { message }).await;
                    }
                    None => {
                        let _ = tx
                            .send(QueryEvent::ResultSet {
                                index: 0,
                                columns: vec![sqlly_core::ResultColumn {
                                    name: "n".into(),
                                    data_type: "int".into(),
                                    nullable: true,
                                }],
                            })
                            .await;
                        let _ = tx
                            .send(QueryEvent::Rows {
                                index: 0,
                                rows: vec![vec![CellValue::I64(1)]],
                            })
                            .await;
                        let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
                    }
                }
            });
            Ok(crate::query::QueryHandle {
                task_id: "capture".into(),
                events: rx,
            })
        }

        async fn cancel(&self, _task_id: &str) -> sqlly_core::StudioResult<()> {
            Ok(())
        }
    }

    fn capture_host(
        db_type: DatabaseType,
        error: Option<&str>,
    ) -> (ServicesToolHost, Arc<ProfileCapture>) {
        let queries = Arc::new(ProfileCapture {
            profiles: Mutex::new(vec![]),
            executed: Mutex::new(vec![]),
            error: error.map(str::to_string),
        });
        let host = ServicesToolHost::new(
            profile(db_type),
            MaskingRules::default(),
            Arc::new(FakeMetadata {
                tables: vec![],
                columns: vec![],
            }),
            Arc::clone(&queries) as Arc<dyn QueryExecutor>,
        );
        (host, queries)
    }

    #[tokio::test]
    async fn readonly_query_runs_raw_sql_under_a_database_enforced_profile() {
        let (host, queries) = capture_host(DatabaseType::Postgres, None);
        host.run_readonly_query("SELECT 1", 10).await.unwrap();
        // The driver wraps exactly once, so the host must hand it raw SQL...
        assert_eq!(queries.executed.lock().unwrap()[0], "SELECT 1");
        // ...under a profile that carries both layers, without touching the
        // user's own profile.
        let ran_under = &queries.profiles.lock().unwrap()[0];
        assert!(ran_under.enforce_read_only);
        assert!(ran_under.block_all_but_select);
        assert!(!host.profile.enforce_read_only);
    }

    #[tokio::test]
    async fn readonly_query_screens_sql_server_side_effects_before_executing() {
        let (host, queries) = capture_host(DatabaseType::SqlServer, None);
        // The SELECT-only check refuses this one,
        let err = host
            .run_readonly_query("SELECT * FROM OPENQUERY(linked, 'SELECT 1')", 10)
            .await
            .unwrap_err();
        assert!(
            err.contains("refused") && err.contains("OPENQUERY"),
            "{err}"
        );
        // and the stricter screen for AI queries what that lets through.
        let err = host
            .run_readonly_query("SELECT * FROM sp_unlisted", 10)
            .await
            .unwrap_err();
        assert!(err.contains("blocked: AI queries run read-only"), "{err}");
        assert!(queries.executed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_kusto_query_that_is_not_a_plain_read_never_reaches_the_cluster() {
        let (host, queries) = capture_host(DatabaseType::Kusto, None);
        for kql in [
            ".show tables",
            ".drop table T",
            "T | evaluate http_request('https://example.com')",
            "externaldata(a:string)['https://example.com/a.csv']",
            "cluster('other').database('db').T | take 1",
        ] {
            assert!(host.run_readonly_query(kql, 10).await.is_err(), "{kql}");
        }
        assert!(queries.executed.lock().unwrap().is_empty());
        host.run_readonly_query("T | take 1", 10).await.unwrap();
        assert_eq!(queries.executed.lock().unwrap()[0], "T | take 1");
    }

    #[tokio::test]
    async fn a_semantic_model_gets_dax_and_nothing_else() {
        let (host, queries) = capture_host(DatabaseType::AnalysisServices, None);
        for text in [
            "DROP TABLE Sales",
            "<Execute/>",
            "SELECT * FROM OPENQUERY(x, 'y')",
        ] {
            assert!(host.run_readonly_query(text, 10).await.is_err(), "{text}");
        }
        assert!(queries.executed.lock().unwrap().is_empty());
        for table in ["Model.Sales 2.0", "Sales 2.0"] {
            host.get_sample_rows(table, 3).await.unwrap();
            let sent = queries.executed.lock().unwrap().pop().unwrap();
            assert_eq!(sent, "EVALUATE\nTOPN(3, 'Sales 2.0')\n", "{table}");
        }
    }

    #[tokio::test]
    async fn database_read_only_refusal_is_explained_not_raw() {
        let (host, _) = capture_host(
            DatabaseType::Postgres,
            Some("ERROR: cannot execute INSERT in a read-only transaction"),
        );
        let err = host
            .run_readonly_query("SELECT sneaky_write()", 10)
            .await
            .unwrap_err();
        assert!(
            err.starts_with("blocked: AI queries run read-only"),
            "{err}"
        );
        assert!(err.contains("cannot execute INSERT"), "{err}");

        // Unrelated engine errors pass through untouched.
        let (host, _) = capture_host(
            DatabaseType::Postgres,
            Some("relation \"t\" does not exist"),
        );
        let err = host
            .run_readonly_query("SELECT * FROM t", 10)
            .await
            .unwrap_err();
        assert_eq!(err, "relation \"t\" does not exist");
    }

    #[tokio::test]
    async fn a_value_with_the_words_of_a_refusal_stays_masked() {
        for (engine, words) in [
            (DatabaseType::Postgres, "read-only transaction"),
            (DatabaseType::MySql, "read only transaction"),
            (DatabaseType::Sqlite, "readonly database"),
        ] {
            let message = format!("invalid input for integer: 'hunter2 {words}'");
            let (host, _) = capture_host(engine, Some(&message));
            let sql = "SELECT CAST(password AS INT) FROM users";
            let err = host.run_readonly_query(sql, 10).await.unwrap_err();
            assert!(!err.contains("hunter2"), "{engine:?}: {err}");
        }
    }

    #[tokio::test]
    async fn readonly_query_caps_rows_and_cancels() {
        let queries = Arc::new(FakeQueries {
            executed: Mutex::new(vec![]),
            cancelled: Mutex::new(0),
            row_count: 500,
        });
        let cancelled = Arc::clone(&queries);
        let host = ServicesToolHost::new(
            profile(DatabaseType::SqlServer),
            MaskingRules::default(),
            Arc::new(FakeMetadata {
                tables: vec![],
                columns: vec![],
            }),
            queries,
        );
        let rendered = host
            .run_readonly_query("SELECT * FROM t", 100)
            .await
            .unwrap();
        assert!(rendered.contains("100 rows shown"));
        assert!(rendered.contains("more available"));
        assert_eq!(*cancelled.cancelled.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn sample_rows_uses_dialect_limit_syntax() {
        let sqlserver_queries = Arc::new(FakeQueries {
            executed: Mutex::new(vec![]),
            cancelled: Mutex::new(0),
            row_count: 1,
        });
        let host = ServicesToolHost::new(
            profile(DatabaseType::SqlServer),
            MaskingRules::default(),
            Arc::new(FakeMetadata {
                tables: vec![],
                columns: vec![],
            }),
            Arc::clone(&sqlserver_queries) as Arc<dyn QueryExecutor>,
        );
        host.get_sample_rows("dbo.users", 20).await.unwrap();
        let sql = sqlserver_queries.executed.lock().unwrap()[0].clone();
        assert!(sql.starts_with("SELECT TOP (20)"));

        let postgres_queries = Arc::new(FakeQueries {
            executed: Mutex::new(vec![]),
            cancelled: Mutex::new(0),
            row_count: 1,
        });
        let host = ServicesToolHost::new(
            profile(DatabaseType::Postgres),
            MaskingRules::default(),
            Arc::new(FakeMetadata {
                tables: vec![],
                columns: vec![],
            }),
            Arc::clone(&postgres_queries) as Arc<dyn QueryExecutor>,
        );
        host.get_sample_rows("users", 20).await.unwrap();
        let sql = postgres_queries.executed.lock().unwrap()[0].clone();
        assert!(sql.ends_with("LIMIT 20"));
    }

    #[tokio::test]
    async fn list_tables_requires_database() {
        let mut profile = profile(DatabaseType::SqlServer);
        profile.database = None;
        let host = ServicesToolHost::new(
            profile,
            MaskingRules::default(),
            Arc::new(FakeMetadata {
                tables: vec![],
                columns: vec![],
            }),
            Arc::new(FakeQueries {
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(0),
                row_count: 0,
            }),
        );
        let err = host.list_tables(None).await.unwrap_err();
        assert!(err.contains("connect to a database"));
    }

    /// Answers every query with the same result, or with an error.
    struct Fixed {
        columns: Vec<&'static str>,
        row: Vec<CellValue>,
        error: Option<&'static str>,
    }

    #[async_trait]
    impl QueryExecutor for Fixed {
        async fn execute(
            &self,
            _profile: &ConnectionProfile,
            _sql: &str,
            _row_buffer: usize,
        ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
            let (tx, rx) = mpsc::channel(4);
            let columns = self.columns.iter().map(|name| sqlly_core::ResultColumn {
                name: name.to_string(),
                data_type: "text".into(),
                nullable: true,
            });
            let events = match self.error {
                Some(message) => vec![QueryEvent::Error {
                    message: message.into(),
                }],
                None => vec![
                    QueryEvent::ResultSet {
                        index: 0,
                        columns: columns.collect(),
                    },
                    QueryEvent::Rows {
                        index: 0,
                        rows: vec![self.row.clone()],
                    },
                    QueryEvent::Completed { elapsed_ms: 1 },
                ],
            };
            for event in events {
                tx.try_send(event).unwrap();
            }
            Ok(crate::query::QueryHandle {
                task_id: "fixed".into(),
                events: rx,
            })
        }

        async fn cancel(&self, _task_id: &str) -> sqlly_core::StudioResult<()> {
            Ok(())
        }
    }

    /// A host on a connection that masks `email`.
    fn masking_host(queries: Fixed, columns: Vec<&str>) -> ServicesToolHost {
        let mut profile = profile(DatabaseType::Postgres);
        profile.masking.include.push(sqlly_core::MaskRule {
            pattern: "email".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
        let columns = columns
            .into_iter()
            .map(|name| MetadataNode::new(name, sqlly_core::ObjectKind::Column));
        ServicesToolHost::new(
            profile,
            MaskingRules::default(),
            Arc::new(FakeMetadata {
                tables: vec![],
                columns: columns.collect(),
            }),
            Arc::new(queries),
        )
    }

    #[tokio::test]
    async fn a_model_never_gets_the_values_of_masked_columns() {
        let text = |s: &str| CellValue::String(s.into());
        let host = |columns, row| {
            let queries = Fixed {
                columns,
                row,
                error: None,
            };
            masking_host(queries, vec!["id", "email"])
        };
        let two = host(
            vec!["id", "email"],
            vec![CellValue::I64(7), text("ann@x.org")],
        );
        let sample = two.get_sample_rows("public.users", 5).await.unwrap();
        assert!(sample.contains("7 | [masked]"), "{sample}");

        for sql in [
            "SELECT email AS x FROM users",
            "SELECT upper(email) AS x FROM users",
            "SELECT x FROM (SELECT email AS x FROM users) t",
            "SELECT row_to_json(u) AS x FROM users u",
        ] {
            let one = host(vec!["x"], vec![text("ann@x.org")]);
            let out = one.run_readonly_query(sql, 5).await.unwrap();
            assert!(!out.contains("ann@x.org"), "{sql}: {out}");
        }
        let one = host(vec!["city"], vec![text("Oslo")]);
        let out = one.run_readonly_query("SELECT city FROM users", 5).await;
        assert!(out.unwrap().contains("Oslo"));
        // To MySQL, the rest is not a comment, but its parser does not know it.
        let sql = "SELECT city AS x FROM t WHERE 1=5--1 UNION SELECT email FROM users WHERE email SOUNDS LIKE 'x'";
        for (engine, shown) in [
            (DatabaseType::SqlServer, true),
            (DatabaseType::MySql, false),
        ] {
            let mut one = host(vec!["x"], vec![text("ann@x.org")]);
            one.profile.database_type = engine;
            let out = one.run_readonly_query(sql, 5).await.unwrap();
            assert_eq!(out.contains("ann@x.org"), shown, "{engine:?}: {out}");
        }
    }

    /// What a model gets for each query when its one column, `c`, holds a
    /// value of the masked `users.email`.
    async fn shown(queries: &[(DatabaseType, &'static str)]) -> Vec<(&'static str, bool)> {
        let mut all = Vec::new();
        for (engine, sql) in queries {
            let fixed = Fixed {
                columns: vec!["c"],
                row: vec![CellValue::String("Grimstad".into())],
                error: None,
            };
            let mut host = masking_host(fixed, vec!["id", "city", "users.email"]);
            host.profile.database_type = *engine;
            let out = host.run_readonly_query(sql, 5).await;
            // The policy may refuse it, which returns nothing either.
            let out = out.unwrap_or_else(|refused| {
                println!("refused: {sql}: {refused}");
                String::new()
            });
            all.push((*sql, out.contains("Grimstad")));
        }
        all
    }

    fn all_are(shown: bool, queries: Vec<(&str, bool)>) {
        let other: Vec<_> = queries.iter().filter(|(_, own)| *own != shown).collect();
        assert!(other.is_empty(), "not shown = {shown}: {other:#?}");
    }

    #[tokio::test]
    async fn a_model_gets_no_masked_column_behind_a_hash_comment() {
        all_are(
            false,
            shown(crate::masking::trace_tests::HASH_COMMENTS).await,
        );
    }

    #[tokio::test]
    async fn a_model_gets_no_masked_column_from_a_comment_tidb_runs() {
        all_are(
            false,
            shown(crate::masking::trace_tests::TIDB_COMMENTS).await,
        );
    }

    #[tokio::test]
    async fn a_model_gets_no_masked_column_from_a_comment_mysql_runs() {
        all_are(
            false,
            shown(crate::masking::trace_tests::RUN_COMMENTS).await,
        );
    }

    #[tokio::test]
    async fn a_model_gets_no_masked_column_behind_a_comment_of_another_engine() {
        all_are(
            false,
            shown(crate::masking::trace_tests::OTHER_COMMENTS).await,
        );
    }

    #[tokio::test]
    async fn a_model_gets_no_masked_column_in_words_the_parser_does_not_know() {
        all_are(
            false,
            shown(crate::masking::trace_tests::UNKNOWN_WORDS).await,
        );
    }

    #[tokio::test]
    async fn a_model_gets_no_masked_column_through_tokens_the_parser_misreads() {
        all_are(
            false,
            shown(crate::masking::trace_tests::UNKNOWN_TOKENS).await,
        );
    }

    #[tokio::test]
    async fn a_model_gets_the_result_of_a_query_with_an_ordinary_comment() {
        all_are(
            true,
            shown(crate::masking::trace_tests::HARMLESS_COMMENTS).await,
        );
    }

    #[tokio::test]
    async fn a_model_gets_only_columns_traced_to_unmasked_ones() {
        use crate::masking::trace_tests::cases::{
            ANY_CASE, ANY_CASE_COLUMNS, HARMLESS, LEAKS, reads_of_a_masked_column,
        };
        use crate::masking::trace_tests::{leaks_of_a_table_rule, names, table_rule};
        let text = |s: &str| CellValue::String(s.into());
        let host = |metadata: Vec<&'static str>, columns: &[&'static str]| {
            let queries = Fixed {
                columns: columns.to_vec(),
                row: columns.iter().map(|_| text("ann@x.org")).collect(),
                error: None,
            };
            masking_host(queries, metadata)
        };
        // Only `users` has a masked column.
        let tables = vec!["id", "city", "users.email"];
        for (sql, columns) in LEAKS {
            let one = host(tables.clone(), columns);
            let hidden = one.hidden_columns(sql, &names(columns)).await;
            assert_eq!(hidden.last(), Some(&true), "{sql}");
        }
        for sql in reads_of_a_masked_column() {
            let one = host(tables.clone(), &["x"]);
            // The policy may refuse it, which returns nothing either.
            let out = one.run_readonly_query(&sql, 5).await.unwrap_or_default();
            assert!(!out.contains("ann@x.org"), "{sql}: {out}");
            let hidden = one.hidden_columns(&sql, &names(&["x"])).await;
            assert_eq!(hidden, [true], "{sql}");
        }
        for (sql, columns) in HARMLESS {
            let one = host(tables.clone(), columns);
            let hidden = one.hidden_columns(sql, &names(columns)).await;
            assert!(!hidden.contains(&true), "{sql}");
        }
        for sql in leaks_of_a_table_rule() {
            for pattern in ["users.email", "users.*"] {
                let mut one = host(tables.clone(), &["x"]);
                one.profile.masking = table_rule(pattern);
                let out = one.run_readonly_query(&sql, 5).await.unwrap_or_default();
                assert!(!out.contains("ann@x.org"), "{sql}: {out}");
                let hidden = one.hidden_columns(&sql, &names(&["x"])).await;
                assert_eq!(hidden, [true], "{sql}");
            }
        }
        for (pattern, sql, column) in ANY_CASE {
            let mut one = host(ANY_CASE_COLUMNS.to_vec(), &[*column]);
            one.profile.masking.include[0].pattern = pattern.to_string();
            let out = one.run_readonly_query(sql, 5).await.unwrap();
            assert!(!out.contains("ann@x.org"), "{pattern}: {sql}: {out}");
        }
        let sql = "SELECT id, NULL AS x FROM t UNION ALL SELECT * FROM users";
        let out = host(vec!["id", "email"], &["id", "x"]);
        let out = out.run_readonly_query(sql, 5).await.unwrap();
        assert!(
            out.contains("ann@x.org | [masked]") || out.contains("[masked] | [masked]"),
            "{out}"
        );
        // No table read has a masked column.
        let sql = "SELECT max(id::text) AS m, to_json(t) AS j FROM t";
        let one = host(vec!["id", "city"], &["m", "j"]);
        assert_eq!(
            one.hidden_columns(sql, &names(&["m", "j"])).await,
            [false, false]
        );
    }

    /// SQLite's `rowid` is the value of `id INTEGER PRIMARY KEY`.
    #[tokio::test]
    async fn a_model_does_not_get_a_masked_key_by_its_second_name() {
        for (engine, sql, masked) in [
            (DatabaseType::Sqlite, "SELECT rowid AS x FROM users", true),
            (DatabaseType::Sqlite, "SELECT rowid AS x FROM t", false),
            (DatabaseType::MySql, "SELECT _rowid AS x FROM users", true),
            (
                DatabaseType::SqlServer,
                "SELECT IDENTITYCOL AS x FROM users",
                true,
            ),
            (
                DatabaseType::SqlServer,
                "SELECT IDENTITYCOL AS x FROM t",
                false,
            ),
            (DatabaseType::Postgres, "SELECT ctid AS x FROM users", false),
        ] {
            let queries = Fixed {
                columns: vec!["x"],
                row: vec![CellValue::String("ann@x.org".into())],
                error: None,
            };
            let mut one = masking_host(queries, vec!["city", "users.email"]);
            one.profile.database_type = engine;
            let names = ["x".to_string()];
            assert_eq!(one.hidden_columns(sql, &names).await, [masked], "{sql}");
        }
    }

    /// The mask is saved under the name that the grid shows.
    #[tokio::test]
    async fn a_model_does_not_get_a_masked_column_of_a_semantic_model() {
        for (sql, column, masked) in [
            ("EVALUATE Sales", "Sales[Email]", true),
            (
                "EVALUATE SELECTCOLUMNS(Sales, \"x\", Sales[Email])",
                "[x]",
                true,
            ),
            ("EVALUATE ROW(\"x\", TOCSV(Sales))", "[x]", true),
            ("SELECT * FROM $SYSTEM.DISCOVER_SESSIONS", "x", true),
            ("EVALUATE Vendor", "Vendor[Email]", false),
            (
                "EVALUATE SELECTCOLUMNS(Sales, \"x\", Sales[City])",
                "[x]",
                false,
            ),
        ] {
            let queries = Fixed {
                columns: vec![column],
                row: vec![CellValue::String("ann@x.org".into())],
                error: None,
            };
            let mut one = masking_host(queries, vec![]);
            one.profile.database_type = DatabaseType::AnalysisServices;
            one.profile.masking = Default::default();
            one.profile.masking.include.push(sqlly_core::MaskRule {
                pattern: "Sales[Email]".into(),
                scope: sqlly_core::RuleScope::ColumnName,
            });
            let out = one.run_readonly_query(sql, 5).await.unwrap();
            assert_eq!(out.contains("[masked]"), masked, "{sql}: {out}");
            assert_eq!(out.contains("ann@x.org"), !masked, "{sql}: {out}");
        }
    }

    #[tokio::test]
    async fn a_bracket_in_an_array_does_not_show_a_model_a_masked_table() {
        use crate::masking::trace_tests::table_rule;
        for (rule, masked) in [("other.*", false), ("users.*", true)] {
            let queries = Fixed {
                columns: vec!["a", "c"],
                row: vec![CellValue::Null, CellValue::String("ann@x.org".into())],
                error: None,
            };
            let mut host = masking_host(queries, vec!["id", "email"]);
            host.profile.masking = table_rule(rule);
            let sql = "SELECT ARRAY['a]', 'x'] AS a, email AS c FROM users";
            let out = host.run_readonly_query(sql, 5).await.unwrap();
            assert_eq!(!out.contains("ann@x.org"), masked, "{out}");

            let queries = Fixed {
                columns: vec![],
                row: vec![],
                error: Some("invalid input syntax for type integer: \"ann@x.org\""),
            };
            let mut host = masking_host(queries, vec!["id", "email"]);
            host.profile.masking = table_rule(rule);
            let sql = "SELECT ARRAY['a]', 'x'] AS a, email::int FROM users";
            let error = host.run_readonly_query(sql, 5).await.unwrap_err();
            assert_eq!(!error.contains("ann@x.org"), masked, "{error}");
            assert!(error.contains("invalid input syntax"), "{error}");
        }
    }

    #[tokio::test]
    async fn an_error_does_not_tell_a_model_a_masked_value() {
        let queries = Fixed {
            columns: vec![],
            row: vec![],
            error: Some("invalid input syntax for type integer: \"ann@x.org\""),
        };
        let error = masking_host(queries, vec!["email"])
            .run_readonly_query("SELECT email::int FROM users", 5)
            .await
            .unwrap_err();
        assert!(!error.contains("ann@x.org"), "{error}");
        assert!(error.contains("invalid input syntax"), "{error}");
    }
}
