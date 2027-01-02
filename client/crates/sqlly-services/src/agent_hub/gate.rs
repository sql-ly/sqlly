//! Decides, for one session, what its key may do right now.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use sqlly_core::ConnectionProfile;
use sqlly_intel::metadata::MetadataQuery;
use uuid::Uuid;

use super::key::{AgentKey, AgentScope, closed};
use super::sql_scope::{self, Catalog, CatalogObject};
use super::store::HubStore;
use super::{tools, usage, wrapped};
use crate::Services;
use crate::mcp::policy::McpPolicy;
use crate::mcp::rate_limit::RateClass;
use crate::metadata::MetadataService;

/// How long a list of tables and columns is believed.
const CATALOG_AGE: Duration = Duration::from_secs(15);
/// Views a query may lead to, through other views.
const MAX_VIEWS: usize = 64;

type CatalogKey = (Uuid, String);

pub struct AgentGate {
    store: HubStore,
    id: Uuid,
    /// The digest the session was opened with, so a renewed key ends it.
    hash: String,
    label: String,
    /// The scope at the last call, to notice an edit.
    scope: Mutex<AgentScope>,
    catalogs: Mutex<HashMap<CatalogKey, (Instant, Arc<Catalog>)>>,
}

impl AgentGate {
    pub fn new(store: HubStore, key: &AgentKey) -> Self {
        Self {
            store,
            id: key.id,
            hash: key.hash.clone(),
            label: key.label(),
            scope: Mutex::new(key.scope.clone()),
            catalogs: Mutex::default(),
        }
    }

    pub fn key_id(&self) -> Uuid {
        self.id
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// The key as it stands at this moment. Read again for every call, so a
    /// revoked key stops working in sessions that are already open.
    pub fn current(&self) -> Result<AgentKey, String> {
        self.store.current(self.id, &self.hash, Utc::now())
    }

    /// The connection rules as this key gets them.
    pub fn narrow(&self, policy: McpPolicy) -> McpPolicy {
        match self.current() {
            Ok(key) => key.narrow(policy),
            Err(_) => closed(policy),
        }
    }

    /// Services that cannot leave the scope of the key.
    pub fn wrap(self: &Arc<Self>, services: Services) -> Services {
        wrapped::wrap(self.clone(), services)
    }

    pub fn admit_tool(&self, tool: &str) -> Result<(), String> {
        let key = self.current()?;
        if tools::allowed(&key.scope, tool) {
            Ok(())
        } else {
            Err(format!("refused: this agent key may not use {tool}"))
        }
    }

    /// Whether the scope was edited since the last call, so that nothing
    /// remembered under the old one is used.
    pub(crate) fn scope_changed(&self) -> bool {
        let Ok(key) = self.current() else {
            return true;
        };
        let mut last = self.scope.lock().unwrap();
        let changed = *last != key.scope;
        *last = key.scope;
        changed
    }

    pub fn offers_tool(&self, tool: &str) -> bool {
        self.admit_tool(tool).is_ok()
    }

    pub fn take(&self, class: RateClass, n: u32) -> Result<(), String> {
        let key = self.current()?;
        usage::take(self.store.dir(), self.id, &key.scope, class, n, Utc::now())
    }

    pub(super) fn add_rows(&self, rows: u64) -> Result<(), String> {
        let key = self.current()?;
        if rows == 0 && key.scope.rows_per_day.is_none() {
            return Ok(());
        }
        usage::add_rows(self.store.dir(), self.id, &key.scope, rows, Utc::now())
    }

    /// Rows a tool read without going through the wrapped services.
    pub fn count_rows(&self, rows: usize) -> Result<(), String> {
        self.add_rows(rows as u64)
    }

    /// The key, if it may use this database of this connection.
    pub fn open(
        &self,
        profile: &ConnectionProfile,
        database: Option<&str>,
    ) -> Result<AgentKey, String> {
        let key = self.current()?;
        if !key.scope.allows_connection(profile.id.0) {
            return Err("refused: this agent key may not use this connection".into());
        }
        if key.scope.databases.is_empty() {
            return Ok(key);
        }
        match database.filter(|name| !name.is_empty()) {
            Some(name) if key.scope.allows_database(name) => Ok(key),
            Some(name) => Err(format!(
                "refused: this agent key may not use the database {name}"
            )),
            None => {
                Err("refused: name a database; this agent key is limited to some of them".into())
            }
        }
    }

    pub(super) async fn catalog(
        &self,
        metadata: &dyn MetadataService,
        profile: &ConnectionProfile,
        database: &str,
    ) -> Result<Arc<Catalog>, String> {
        let at = (profile.id.0, database.to_string());
        if let Some((read, catalog)) = self.catalogs.lock().unwrap().get(&at)
            && read.elapsed() < CATALOG_AGE
        {
            return Ok(catalog.clone());
        }
        let catalog = Arc::new(read_catalog(metadata, profile, database).await.map_err(
            |error| {
                format!(
                    "refused: the tables and columns of this database could not be read, so the scope of this agent key could not be checked: {error}"
                )
            },
        )?);
        self.catalogs
            .lock()
            .unwrap()
            .insert(at, (Instant::now(), catalog.clone()));
        Ok(catalog)
    }

    /// The text to run for `sql`, or why this key may not run it.
    pub(crate) async fn admit_query(
        &self,
        metadata: &dyn MetadataService,
        profile: &ConnectionProfile,
        sql: &str,
    ) -> Result<String, String> {
        let database = profile.database.as_deref().unwrap_or_default();
        let key = self.open(profile, Some(database))?;
        usage::check_rows(self.store.dir(), self.id, &key.scope, Utc::now())?;
        if !key.scope.restricts_objects() {
            return Ok(sql.to_string());
        }
        let catalog = self.catalog(metadata, profile, database).await?;
        let (before, query, after) = split_plan_capture(profile, sql);
        let checked = sql_scope::check(profile.database_type, query, &key.scope, &catalog, false)?;
        self.follow_views(metadata, profile, database, &key, &catalog, checked.views)
            .await?;
        Ok(format!("{before}{}{after}", checked.sql))
    }

    /// Read the definition of each view, and of the views it uses. The server
    /// runs a view with its owner's rights, so nothing else would notice that
    /// it returns what this key may not see.
    async fn follow_views(
        &self,
        metadata: &dyn MetadataService,
        profile: &ConnectionProfile,
        database: &str,
        key: &AgentKey,
        catalog: &Catalog,
        mut waiting: Vec<(String, String)>,
    ) -> Result<(), String> {
        let mut done = HashSet::new();
        while let Some((schema, view)) = waiting.pop() {
            if !done.insert((schema.clone(), view.clone())) {
                continue;
            }
            let hint = "; the user can add the view to the trusted views of this key";
            if done.len() > MAX_VIEWS {
                return Err(format!("refused: the query reads too many views{hint}"));
            }
            let query = MetadataQuery::ObjectDefinition {
                schema: schema.clone(),
                object: view.clone(),
            };
            let text = metadata
                .object_definition_text(profile, database, &query)
                .await
                .ok()
                .flatten()
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| {
                    format!("refused: the definition of the view {schema}.{view} could not be read{hint}")
                })?;
            let inside =
                sql_scope::check(profile.database_type, &text, &key.scope, catalog, true)
                    .map_err(|_| {
                        format!(
                            "refused: the view {schema}.{view} reads something this agent key may not, or could not be followed{hint}"
                        )
                    })?;
            waiting.extend(inside.views);
        }
        Ok(())
    }

    /// Whether the key sees all of an object, so that its definition may be
    /// shown.
    pub(crate) async fn sees_whole(
        &self,
        metadata: &dyn MetadataService,
        profile: &ConnectionProfile,
        database: &str,
        schema: &str,
        name: &str,
    ) -> Result<(), String> {
        let key = self.open(profile, Some(database))?;
        if !key.scope.restricts_objects() {
            return Ok(());
        }
        let refused = || {
            format!(
                "refused: the definition of {schema}.{name} is not available to this agent key, because the key does not see everything it may mention"
            )
        };
        let catalog = self.catalog(metadata, profile, database).await?;
        let found = catalog.find((!schema.is_empty()).then_some(schema), name);
        let whole = |object: &&CatalogObject| {
            catalog.allows(&key.scope, object)
                && object
                    .columns
                    .iter()
                    .all(|column| catalog.shows(&key.scope, object, column))
        };
        if found.is_empty() || !found.iter().all(whole) {
            return Err(refused());
        }
        let views = found
            .iter()
            .filter(|object| object.is_view)
            .map(|object| (object.schema.clone(), object.name.clone()))
            .collect();
        self.follow_views(metadata, profile, database, &key, &catalog, views)
            .await
            .map_err(|_| refused())
    }

    /// Whether the agent may propose this change.
    pub async fn check_change(
        &self,
        metadata: &dyn MetadataService,
        profile: &ConnectionProfile,
        database: &str,
        sql: &str,
    ) -> Result<(), String> {
        let key = self.open(profile, Some(database))?;
        if !key.scope.propose_changes {
            return Err("refused: this agent key may not propose changes".into());
        }
        if !key.scope.restricts_objects() {
            return Ok(());
        }
        let catalog = self.catalog(metadata, profile, database).await?;
        let views = sql_scope::check_change(profile.database_type, sql, &key.scope, &catalog)?;
        self.follow_views(metadata, profile, database, &key, &catalog, views)
            .await
    }

    /// Whether the key is limited to some objects of a database, so that what
    /// cannot be judged against a table has to stay closed.
    pub(crate) fn restricts_objects(&self) -> Result<bool, String> {
        Ok(self.current()?.scope.restricts_objects())
    }

    /// Whether a definition may be shown: it can name other tables, in a
    /// foreign key or a trigger.
    pub(crate) async fn admit_definition(
        &self,
        metadata: &dyn MetadataService,
        profile: &ConnectionProfile,
        database: &str,
        text: &str,
    ) -> Result<(), String> {
        let key = self.open(profile, Some(database))?;
        if !key.scope.restricts_objects() {
            return Ok(());
        }
        let catalog = self.catalog(metadata, profile, database).await?;
        if sql_scope::mentions_hidden(text, &key.scope, &catalog) {
            return Err("refused: this definition names tables or columns that this agent key may not see; use get_schema_context for the columns".into());
        }
        Ok(())
    }

    /// For tools that open a table without SQL and return all of it.
    pub async fn check_whole_table(
        &self,
        metadata: &dyn MetadataService,
        profile: &ConnectionProfile,
        schema: &str,
        table: &str,
    ) -> Result<(), String> {
        let database = profile.database.as_deref().unwrap_or_default();
        let key = self.open(profile, Some(database))?;
        usage::check_rows(self.store.dir(), self.id, &key.scope, Utc::now())?;
        self.sees_whole(metadata, profile, database, schema, table)
            .await
            .map_err(|_| {
                format!("refused: this agent key does not see all of {table}, so it cannot use this tool on it")
            })
    }
}

/// `EXPLAIN …` as SQLLY writes it, around the query it explains.
fn split_plan_capture<'a>(
    profile: &ConnectionProfile,
    sql: &'a str,
) -> (&'a str, &'a str, &'a str) {
    const HOLE: &str = "\u{1}";
    let mut forms = vec![("EXPLAIN USING JSON ".to_string(), String::new())];
    if let Some(dialect) = crate::mcp::host::plan_dialect_for(profile.database_type) {
        let form = sqlly_intel::plans::estimated_capture_sql(dialect, HOLE);
        if let Some((before, after)) = form.split_once(HOLE) {
            forms.push((before.to_string(), after.to_string()));
        }
    }
    for (before, after) in forms {
        if before.is_empty() {
            continue;
        }
        if let Some(query) = sql
            .strip_prefix(before.as_str())
            .and_then(|rest| rest.strip_suffix(after.as_str()))
        {
            let end = before.len() + query.len();
            return (&sql[..before.len()], query, &sql[end..]);
        }
    }
    ("", sql, "")
}

async fn read_catalog(
    metadata: &dyn MetadataService,
    profile: &ConnectionProfile,
    database: &str,
) -> sqlly_core::StudioResult<Catalog> {
    let columns = metadata.list_all_columns(profile, database).await?;
    let mut tables = metadata.list_tables(profile, database, None).await?;
    if let Ok(external) = metadata.list_external_tables(profile, database, None).await {
        tables.extend(external);
    }
    let default_schema = crate::mcp::host::default_schema(profile);
    let named = |schema: &str| {
        if schema.is_empty() {
            default_schema.clone()
        } else {
            schema.to_string()
        }
    };
    let mut objects: Vec<CatalogObject> = Vec::new();
    let mut at: HashMap<(String, String), usize> = HashMap::new();
    for row in columns {
        let schema = named(&row.schema);
        let index = *at
            .entry((schema.clone(), row.object.clone()))
            .or_insert_with(|| {
                // Whatever is not listed as a table is looked through as a
                // view: a materialized view or synonym may read anything.
                let table = tables.iter().find(|table| {
                    table.name == row.object
                        && table.schema.as_deref().is_none_or(|s| named(s) == schema)
                });
                objects.push(CatalogObject {
                    schema: schema.clone(),
                    name: row.object.clone(),
                    is_view: table.is_none(),
                    columns: Vec::new(),
                    parent: table.and_then(|table| table.partition_of.clone()),
                });
                objects.len() - 1
            });
        objects[index].columns.push(row.column);
    }
    Ok(Catalog {
        database: database.to_string(),
        objects,
    })
}
