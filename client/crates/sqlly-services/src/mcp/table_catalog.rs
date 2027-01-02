//! What the database itself says about the names that an agent uses, for the
//! table lists ([`super::table_policy`]): the schema of a name without one,
//! and the tables behind a view or a synonym.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use sqlly_core::connection::ConnectionProfile;
use sqlly_core::{CellValue, ConnectionKind, DatabaseType, ResultColumn, StudioError};
use sqlly_intel::metadata::MetadataQuery;
use sqlly_intel::query::safety::{
    check_ai_beside_tables, check_ai_stays_inside, check_ai_table_stays_inside,
    tables_named_like_files,
};
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::clickhouse_engines;
use super::host::McpExecControl;
use super::table_policy::{Place, Ruling, TablePolicy, TableRules};
use super::table_reader::{self, Named, Reads, Unread};
use crate::connection::ConnectionManager;
use crate::metadata::{MetadataNode, MetadataService};
use crate::query::{QueryEvent, QueryExecutor};
use crate::services::Services;

/// Views to look into for one statement.
const MAX_VIEWS: usize = 40;
/// How long the database may take to answer all of it.
const TIME: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });
/// A tool checks its statement more than once.
const REUSED_FOR: Duration = Duration::from_secs(10);
/// How long the answers wait for another try after the time ran out.
const UNFINISHED_FOR: Duration = Duration::from_secs(120);
const START: &str = "refused: the MCP table policy limits this connection, and";

/// PostgreSQL prints a view without the schemas on the login's search path,
/// but keeps which tables it reads.
pub(super) const POSTGRES_READS: &str = "SELECT DISTINCT vn.nspname::text, v.relname::text, tn.nspname::text, t.relname::text \
    FROM pg_catalog.pg_rewrite r \
    JOIN pg_catalog.pg_class v ON v.oid = r.ev_class \
    JOIN pg_catalog.pg_namespace vn ON vn.oid = v.relnamespace \
    JOIN pg_catalog.pg_depend d ON d.objid = r.oid \
    JOIN pg_catalog.pg_class dc ON dc.oid = d.classid AND dc.relname = 'pg_rewrite' \
    JOIN pg_catalog.pg_class rc ON rc.oid = d.refclassid AND rc.relname = 'pg_class' \
    JOIN pg_catalog.pg_class t ON t.oid = d.refobjid \
    JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace \
    WHERE v.relkind IN ('v', 'm') AND t.oid <> v.oid \
    AND vn.nspname NOT IN ('pg_catalog', 'information_schema')";
const MAX_READS: usize = 100_000;

/// Schema and name.
type Object = (String, String);

/// The part of the server that one set of lists is about.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct Scope {
    /// Empty: where the connection points.
    database: String,
    /// For engines that list one schema at a time. `None`: the own one.
    schema: Option<String>,
}

/// Each list is kept as soon as it is read, so a second try goes on where the
/// time ran out.
#[derive(Default)]
struct Names {
    scope: Scope,
    /// The database that the names in here belong to, if it is another one.
    elsewhere: Option<String>,
    views: OnceCell<Vec<MetadataNode>>,
    materialized: OnceCell<Vec<MetadataNode>>,
    synonyms: OnceCell<Vec<MetadataNode>>,
    tables: OnceCell<Vec<MetadataNode>>,
    schemas: OnceCell<Vec<String>>,
    definitions: tokio::sync::Mutex<HashMap<Object, Option<String>>>,
    /// What each view reads. Empty if the server does not say.
    reads: OnceCell<HashMap<Object, Vec<Object>>>,
}

impl Names {
    fn views(&self) -> impl Iterator<Item = &MetadataNode> {
        [&self.views, &self.materialized]
            .into_iter()
            .filter_map(|list| list.get())
            .flatten()
    }

    fn synonyms(&self) -> impl Iterator<Item = &MetadataNode> {
        self.synonyms.get().into_iter().flatten()
    }

    /// `parts` with the database that they are in, if it is another one.
    fn in_full(&self, mut parts: Vec<String>) -> Vec<String> {
        if let Some(database) = self.elsewhere.as_ref().filter(|_| parts.len() < 3) {
            if parts.len() == 1 {
                parts.insert(0, String::new());
            }
            parts.insert(0, database.clone());
        }
        parts
    }
}

/// What is known of the server behind one connection.
#[derive(Default)]
struct Known {
    /// What SQL Server calls itself.
    server: OnceCell<Option<String>>,
    databases: OnceCell<Vec<String>>,
    clickhouse: OnceCell<clickhouse_engines::Tables>,
    names: Mutex<HashMap<Scope, Arc<Names>>>,
}

/// With the time until which it may be used.
type NamesCache = Mutex<HashMap<(Uuid, String), (Instant, Arc<Known>)>>;

/// A list that an engine does not have is empty; one that could not be read
/// is an error.
fn listed<T: Default>(what: &str, list: Result<T, StudioError>) -> Result<T, String> {
    match list {
        Ok(list) => Ok(list),
        Err(
            StudioError::NotImplemented(_)
            | StudioError::CapabilityNotSupported(_)
            | StudioError::CapabilityNotSupportedMessage(_),
        ) => Ok(T::default()),
        Err(error) => Err(format!(
            "{START} the database did not give {what}, so it is not known which tables this reads \
             ({error}). Try again, or tell the user"
        )),
    }
}

/// Whether a server refuses to show a definition, as opposed to failing: a
/// sign-in, a quota and a timeout are failures. By the server's own codes,
/// which the error text carries, where it gives them.
fn hides(kind: ConnectionKind, error: &StudioError) -> bool {
    // The ClickHouse driver takes every HTTP 403 for a sign-in error, and a
    // missing right (497) comes as one.
    let is_sign_in = matches!(
        error,
        StudioError::Authentication(_) | StudioError::AuthenticationMessage(_)
    );
    if is_sign_in && kind != ConnectionKind::ClickHouseHttp {
        return false;
    }
    let own: &[&str] = match kind {
        ConnectionKind::Tds => &["msg 229,", "msg 230,", "msg 262,", "msg 297,", "msg 300,"],
        ConnectionKind::MySqlWire => &["(1142):", "(1143):", "(1227):"],
        // Its code does not reach the text.
        ConnectionKind::PostgresWire => &["error: permission denied for "],
        ConnectionKind::RedshiftWire => &["(sqlstate 42501)"],
        ConnectionKind::ClickHouseHttp => &["code: 497."],
        ConnectionKind::OracleNet => &["ora-31603", "ora-01031"],
        ConnectionKind::SnowflakeHttp => &["code 003001", "code 002003", "sqlstate 42501"],
        ConnectionKind::BigQueryHttp => &["access denied:"],
        ConnectionKind::DatabricksHttp => &["(permission_denied", "[insufficient_permissions"],
        _ => &[],
    };
    let error = error.to_string().to_lowercase();
    own.iter().any(|code| error.contains(code))
}

/// With the server, the way to it and the login, which an edit can change.
/// The same address behind two tunnels is two servers.
fn key(profile: &ConnectionProfile) -> (Uuid, String) {
    (profile.id.0, profile.session_identity())
}

fn database_of(profile: &ConnectionProfile, other: &str) -> String {
    if other.is_empty() {
        profile.database.clone().unwrap_or_default()
    } else {
        other.to_string()
    }
}

fn is(node: &MetadataNode, name: &str) -> bool {
    node.name.eq_ignore_ascii_case(name)
}

/// The check of the table lists, for everything that lets a model read: the
/// MCP server and SQLLY's own AI features.
pub struct TableLists {
    connections: Arc<dyn ConnectionManager>,
    metadata: Arc<dyn MetadataService>,
    queries: Arc<dyn QueryExecutor>,
    names: Arc<NamesCache>,
}

/// What a query gave: its columns, its rows, and whether there were more.
type Rows = (Vec<ResultColumn>, Vec<Vec<CellValue>>, bool);

/// Run `sql` and read up to `limit` rows of its first result. `explain` turns
/// what the database says about an error into what may be shown.
pub(super) async fn rows_of(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
    limit: usize,
    control: &McpExecControl,
    explain: impl Fn(String) -> String,
) -> Result<Rows, String> {
    let handle = queries
        .execute(profile, sql, 256)
        .await
        .map_err(|error| explain(error.to_string()))?;
    let task_id = handle.task_id.clone();
    let mut events = handle.events;
    let mut columns: Vec<sqlly_core::ResultColumn> = Vec::new();
    let mut rows: Vec<Vec<sqlly_core::CellValue>> = Vec::new();
    let mut more = false;
    loop {
        let next_event = tokio::select! {
            biased;
            _ = control.cancel.cancelled() => {
                let _ = queries.cancel(&task_id).await;
                return Err("Request cancelled by client.".into());
            }
            ev = events.recv() => ev,
        };
        let Some(event) = next_event else {
            break;
        };
        match event {
            QueryEvent::ResultSet {
                index,
                columns: cols,
            } => {
                if index > 0 {
                    more = true;
                    break;
                }
                columns = cols;
            }
            QueryEvent::Rows { index, rows: batch } => {
                if index > 0 {
                    more = true;
                    break;
                }
                for row in batch {
                    if rows.len() >= limit {
                        more = true;
                        let _ = queries.cancel(&task_id).await;
                        break;
                    }
                    rows.push(row);
                }
                if more {
                    break;
                }
            }
            QueryEvent::Error { message } => return Err(explain(message)),
            QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
            _ => {}
        }
    }
    Ok((columns, rows, more))
}

/// Whether a short name is one of ClickHouse's own tables here.
fn is_in_system(profile: &ConnectionProfile) -> bool {
    profile.database_type.connection_kind() == ConnectionKind::ClickHouseHttp
        && profile.database.as_deref() == Some("system")
}

/// What `sql` reads, without the names in `own`. `files`: AI may read files on
/// this connection.
fn read_beside(
    engine: DatabaseType,
    sql: &str,
    own: &[String],
    files: bool,
) -> Result<Reads, Unread> {
    let mut reads = if files {
        table_reader::read_beside_files(engine, sql)?
    } else {
        table_reader::read(engine, sql)?
    };
    reads.tables.retain(|table| match table.parts.as_slice() {
        [name] => !own.iter().any(|own| own.eq_ignore_ascii_case(name)),
        _ => true,
    });
    Ok(reads)
}

/// Refuse a statement of an AI that reaches outside the database. DuckDB takes
/// `raw.json` for a file only if schema `raw` has no table `json`, so such
/// names are looked up. What cannot be looked up counts as a file.
pub(crate) async fn stays_inside(
    metadata: &dyn MetadataService,
    profile: &ConnectionProfile,
    sql: &str,
) -> Result<(), String> {
    let Err(why) = check_ai_stays_inside(profile, sql) else {
        return Ok(());
    };
    let names = tables_named_like_files(profile, sql);
    if names.is_empty() || names.len() > MAX_VIEWS {
        return Err(why);
    }
    let db = database_of(profile, "");
    let all_exist = async {
        for [schema, table] in &names {
            let fits = |node: &MetadataNode| {
                let in_it = node.schema.as_deref();
                is(node, table) && in_it.is_some_and(|own| own.eq_ignore_ascii_case(schema))
            };
            let tables = metadata.list_tables(profile, &db, None).await;
            let exists = tables.is_ok_and(|all| all.iter().any(fits)) || {
                let views = metadata.list_views(profile, &db, None).await;
                views.is_ok_and(|all| all.iter().any(fits))
            };
            if !exists {
                return false;
            }
        }
        true
    };
    if !tokio::time::timeout(TIME, all_exist).await.unwrap_or(false) {
        return Err(why);
    }
    check_ai_beside_tables(profile, sql, &names)
}

/// The same for a table that an AI names by itself.
pub(crate) async fn table_stays_inside(
    metadata: &dyn MetadataService,
    profile: &ConnectionProfile,
    table: &str,
) -> Result<(), String> {
    let Err(why) = check_ai_table_stays_inside(profile, table) else {
        return Ok(());
    };
    // Quoted, so that the name is read as one and nothing else.
    let trim = |c: char| matches!(c, '"' | '`' | '[' | ']') || c.is_whitespace();
    let parts: Vec<String> = table
        .split('.')
        .map(|part| format!("\"{}\"", part.trim_matches(trim).replace('"', "\"\"")))
        .collect();
    if parts.len() != 2 {
        return Err(why);
    }
    let sql = format!("SELECT * FROM {}", parts.join("."));
    stays_inside(metadata, profile, &sql).await.map_err(|_| why)
}

const ON_A_MODEL: &str = "refused: the MCP table policy limits this connection, and SQLLY cannot \
                          check such a list on queries to a semantic model yet, so it runs none. \
                          list_tables and describe_table still work";

/// The table rules for a KQL query. Whether a name is a table or a column
/// takes the server's catalog, so a denied name counts wherever it stands,
/// and a query that is not surely understood is refused.
fn check_kusto_names(tp: &TablePolicy, database: Option<&str>, kql: &str) -> Result<(), String> {
    // `*` allows every table, so there is nothing to check.
    if !tp.allow.is_empty() && !tp.allow.iter().any(|own| own.trim() == "*") {
        return Err(
            "refused: the MCP table policy lists allowed tables, and SQLLY cannot check such a \
             list on KQL queries yet, so it runs none. The user can use denied tables instead \
             for this connection under Settings > AI > MCP. A global list of allowed tables \
             counts here, too"
                .into(),
        );
    }
    if tp.deny.iter().all(|own| own.trim().is_empty()) {
        return Ok(());
    }
    if kql.trim_start().starts_with('.') {
        return Err(
            "refused: the MCP table policy limits this connection, and a management command \
             may show any table. Use list_tables or describe_table"
                .into(),
        );
    }
    let Some(query) = crate::masking::names_in_kql(kql, database) else {
        return Err(
            "refused: the MCP table policy denies tables, and SQLLY cannot tell which tables \
             this query reads. Use plain table names and simple operators; plugins, stored \
             functions and some built-in functions are not accepted here"
                .into(),
        );
    };
    match crate::mcp::table_policy::kql_refusal(&tp.deny, database, &query) {
        Some(why) => Err(format!("refused: {why}")),
        None => Ok(()),
    }
}

impl TableLists {
    pub(super) fn new(services: &Services) -> Self {
        Self::remembering(services, Arc::default())
    }

    /// For the app, which makes one of these for each question to a model:
    /// what the database said is kept from one to the next.
    pub(super) fn of_the_app(services: &Services) -> Self {
        static NAMES: LazyLock<Arc<NamesCache>> = LazyLock::new(Arc::default);
        Self::remembering(services, NAMES.clone())
    }

    fn remembering(services: &Services, names: Arc<NamesCache>) -> Self {
        Self {
            connections: services.connections.clone(),
            metadata: services.metadata.clone(),
            queries: services.queries.clone(),
            names,
        }
    }

    /// The rows of one of the queries in here, which read only what the
    /// server says about itself.
    /// A question of the check itself. It does not go through the tenant
    /// filter check, so its text is one of those written in this file: the
    /// type keeps out anything that is put together while SQLLY runs.
    async fn rows(
        &self,
        profile: &ConnectionProfile,
        sql: &'static str,
        limit: usize,
    ) -> Result<Rows, String> {
        let mut profile = profile.clone();
        profile.enforce_read_only = true;
        sqlly_intel::query::safety::check_connection_policy_for(&profile, sql)
            .map_err(|error| error.to_string())?;
        let control = McpExecControl::default();
        rows_of(self.queries.as_ref(), &profile, sql, limit, &control, |e| e).await
    }

    pub(in crate::mcp) async fn database_names(
        &self,
        profile: &ConnectionProfile,
    ) -> Result<Vec<String>, String> {
        if crate::mcp::broker::needs_app(profile) {
            return self.databases_through_app(profile).await;
        }
        let databases = self.connections.list_databases(profile).await;
        let databases = databases.map_err(|error| error.to_string())?;
        Ok(databases.into_iter().map(|db| db.name).collect())
    }

    async fn databases_through_app(
        &self,
        profile: &ConnectionProfile,
    ) -> Result<Vec<String>, String> {
        // Where to ask when the connection does not name a database.
        let start = profile
            .database
            .clone()
            .filter(|name| !name.is_empty())
            .or_else(|| {
                use sqlly_lang::sqlmodel::Dialect;
                match profile.database_type.family() {
                    Dialect::SqlServer => Some("master".into()),
                    Dialect::Postgres => Some("postgres".into()),
                    Dialect::MySql => Some("information_schema".into()),
                    _ => None,
                }
            })
            .unwrap_or_default();
        let rows = self
            .metadata
            .run_metadata_query(
                profile,
                &start,
                &sqlly_intel::metadata::MetadataQuery::Databases,
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(rows
            .iter()
            .filter_map(|row| match row.first() {
                Some(CellValue::String(name)) => Some(name.clone()),
                _ => None,
            })
            .collect())
    }

    /// Refuse a table that a tool was given by name, if the lists deny it or it
    /// is a file.
    pub(in crate::mcp) async fn check_table(
        &self,
        tp: &TableRules,
        profile: &ConnectionProfile,
        table: &str,
    ) -> Result<(), String> {
        // Also without any list.
        table_stays_inside(self.metadata.as_ref(), profile, table).await?;
        if tp.is_empty() {
            return Ok(());
        }
        tp.policy.readable()?;
        let short = !table.contains('.') && is_in_system(profile);
        let full = if short {
            format!("system.{table}")
        } else {
            table.to_string()
        };
        if let Some(why) = table_reader::statistics(profile.database_type, &full) {
            return Err(format!(
                "refused: the MCP table policy limits this connection, and {why}"
            ));
        }
        let trim = |c: char| matches!(c, '"' | '`' | '[' | ']') || c.is_whitespace();
        let named = Named {
            parts: table
                .split('.')
                .map(|part| part.trim_matches(trim).to_string())
                .collect(),
            wildcard: false,
            only_deny: false,
        };
        let open = match tp.on_parameter(table) {
            Ruling::Fine => Vec::new(),
            Ruling::Refused(why) => return Err(why),
            ruling => vec![(named.clone(), ruling)],
        };
        self.check_by_catalog(tp, profile, open, &[named], &[])
            .await
    }

    /// Refuse a statement that names a table the lists deny, or may do so, and
    /// one that reaches outside the database.
    pub(in crate::mcp) async fn check_sql(
        &self,
        tp: &TableRules,
        profile: &ConnectionProfile,
        sql: &str,
    ) -> Result<(), String> {
        // Also without any list.
        stays_inside(self.metadata.as_ref(), profile, sql).await?;
        self.check_sql_beside(tp, profile, sql, &[]).await
    }

    /// The lists alone, where `own` are names in `sql` that are no tables of the
    /// database, but stand for something that is checked on its own.
    pub(in crate::mcp) async fn check_sql_beside(
        &self,
        tp: &TableRules,
        profile: &ConnectionProfile,
        sql: &str,
        own: &[String],
    ) -> Result<(), String> {
        if tp.is_empty() {
            return Ok(());
        }
        tp.policy.readable()?;
        // Each kind is listed, so that a new language cannot be forgotten.
        match profile.database_type.connection_kind() {
            ConnectionKind::KustoHttp => {
                return check_kusto_names(&tp.policy, profile.database.as_deref(), sql);
            }
            // Its requests are no SQL, so what one reads is not known.
            ConnectionKind::DocStore => {
                return Err(format!(
                    "refused: the MCP table policy limits this connection, and what a request to \
                     {} reads is not known",
                    profile.database_type.display_name()
                ));
            }
            // Redis has keys and no tables for a list to name.
            ConnectionKind::Resp => return Ok(()),
            // A measure, a relationship or a calculated column can bring in a
            // table that the text does not name.
            ConnectionKind::AnalysisServicesHttp => return Err(ON_A_MODEL.into()),
            ConnectionKind::Tds
            | ConnectionKind::PostgresWire
            | ConnectionKind::MySqlWire
            | ConnectionKind::SqliteFile
            | ConnectionKind::HranaHttp
            | ConnectionKind::DuckDbFile
            | ConnectionKind::ClickHouseHttp
            | ConnectionKind::OracleNet
            | ConnectionKind::Drda
            | ConnectionKind::Odbc
            | ConnectionKind::HttpApi
            | ConnectionKind::SnowflakeHttp
            | ConnectionKind::BigQueryHttp
            | ConnectionKind::DatabricksHttp
            | ConnectionKind::RedshiftWire
            | ConnectionKind::Proprietary
            | ConnectionKind::LanceLocal => {}
        }
        let files = profile.ai_may_read_files;
        let read = read_beside(profile.database_type, sql, own, files);
        let (reads, open) = tp.on_statement(sql, read)?;
        if is_in_system(profile)
            && let Some(why) = table_reader::statistics_in_system(sql, &reads.tables)
        {
            return Err(format!(
                "refused: the MCP table policy limits this connection, and {why}"
            ));
        }
        if reads.moves
            && let Some((_, Ruling::Depends { why, .. })) = open.first()
        {
            return Err(why.clone());
        }
        self.check_by_catalog(tp, profile, open, &reads.tables, &reads.used)
            .await
    }

    /// Whether an agent may see `sql`, which somebody else ran in `database`,
    /// if that is known. Nobody can be asked what a name stands for, so a text
    /// that may read a denied table counts as one that does. It goes by the
    /// names in the text and does not look into views.
    pub(super) fn may_share(
        policy: &TablePolicy,
        engine: DatabaseType,
        database: Option<&str>,
        sql: &str,
    ) -> bool {
        let rules = TableRules {
            policy: policy.clone(),
            place: Place::of(engine, database),
        };
        rules
            .on_statement(sql, read_beside(engine, sql, &[], false))
            .is_ok_and(|(_, unclear)| unclear.is_empty())
    }

    /// The part of the check that needs no database. For the notebook's own
    /// data, which has no views of a connection in it.
    pub(super) fn check_local_sql(
        tp: &TableRules,
        engine: DatabaseType,
        sql: &str,
        own: &[String],
    ) -> Result<(), String> {
        let (_, open) = tp.on_statement(sql, read_beside(engine, sql, own, false))?;
        let unclear = open.into_iter().find_map(|(_, ruling)| match ruling {
            Ruling::Depends { why, sure: true } => Some(why),
            _ => None,
        });
        unclear.map_or(Ok(()), Err)
    }

    /// What is known of the server, from an earlier check if that was just now.
    fn known(&self, profile: &ConnectionProfile) -> Arc<Known> {
        let now = Instant::now();
        let mut cache = self.names.lock().unwrap();
        cache.retain(|_, (until, _)| *until > now);
        let fresh = || (now + REUSED_FOR, Arc::default());
        cache.entry(key(profile)).or_insert_with(fresh).1.clone()
    }

    #[cfg(test)]
    pub(super) fn shares_lists(&self, one: &ConnectionProfile, other: &ConnectionProfile) -> bool {
        Arc::ptr_eq(&self.known(one), &self.known(other))
    }

    fn keep(&self, profile: &ConnectionProfile, known: &Arc<Known>, finished: bool) {
        let now = Instant::now();
        let mut cache = self.names.lock().unwrap();
        let (until, own) = cache
            .entry(key(profile))
            .or_insert_with(|| (now, known.clone()));
        if !Arc::ptr_eq(own, known) {
            return;
        }
        *until = if finished {
            (*until).min(now + REUSED_FOR)
        } else {
            now + UNFINISHED_FOR
        };
    }

    async fn databases<'a>(
        &self,
        profile: &ConnectionProfile,
        known: &'a Known,
    ) -> Result<&'a Vec<String>, String> {
        known
            .databases
            .get_or_try_init(|| async {
                self.database_names(profile).await.map_err(|error| {
                    format!(
                        "{START} the database did not give its databases, so it is not known \
                         which tables this reads ({error}). Try again, or tell the user"
                    )
                })
            })
            .await
    }

    /// Whether `name`, the first of four parts, is this SQL Server itself and
    /// not a linked one.
    async fn is_this_server(
        &self,
        profile: &ConnectionProfile,
        known: &Known,
        name: &str,
    ) -> Result<bool, String> {
        let server = known
            .server
            .get_or_try_init(|| async {
                let sql = "SELECT CONVERT(nvarchar(256), @@SERVERNAME) AS name";
                let (_, rows, _) = self.rows(profile, sql, 1).await.map_err(|error| {
                    format!(
                        "{START} the server did not give its name, so it is not known which \
                             tables this reads ({error}). Try again, or tell the user"
                    )
                })?;
                Ok::<_, String>(rows.into_iter().flatten().find_map(|cell| match cell {
                    CellValue::String(text) => Some(text),
                    _ => None,
                }))
            })
            .await?;
        Ok(server
            .as_deref()
            .is_some_and(|own| own.eq_ignore_ascii_case(name)))
    }

    /// Every table of a ClickHouse server with its engine.
    async fn clickhouse_tables<'a>(
        &self,
        profile: &ConnectionProfile,
        known: &'a Known,
    ) -> Result<&'a clickhouse_engines::Tables, String> {
        let failed = |why: &str| {
            format!(
                "{START} the database did not give the engines of its tables, so it is not known \
                 which tables this reads ({why}). Try again, or tell the user"
            )
        };
        known
            .clickhouse
            .get_or_try_init(|| async {
                let rows = self.rows(profile, clickhouse_engines::LIST, MAX_READS);
                let (_, rows, more) = rows.await.map_err(|error| failed(&error))?;
                if more {
                    return Err(failed("there are too many"));
                }
                clickhouse_engines::Tables::read(rows).ok_or_else(|| failed("not readable"))
            })
            .await
    }

    /// The databases that `name` can mean, in the server's own spelling. The
    /// name comes from a query, and only what the server lists is put into a
    /// lookup.
    async fn listed_databases(
        &self,
        profile: &ConnectionProfile,
        known: &Known,
        name: &str,
    ) -> Result<Vec<String>, String> {
        let all = self.databases(profile, known).await?;
        let found: Vec<String> = all
            .iter()
            .filter(|own| own.eq_ignore_ascii_case(name))
            .cloned()
            .collect();
        if found.is_empty() {
            return Err(format!(
                "{START} the database does not list `{name}`, so it is not known which tables \
                 this reads. Check the name with list_databases, or tell the user"
            ));
        }
        Ok(found)
    }

    /// The lists that tell whether `table` is a view.
    async fn names(
        &self,
        tp: &TableRules,
        profile: &ConnectionProfile,
        known: &Known,
        table: &Named,
    ) -> Result<Vec<Arc<Names>>, String> {
        let part = |at: usize| {
            let part = table.parts.iter().rev().nth(at);
            part.filter(|part| !part.is_empty()).cloned()
        };
        if profile.database_type.connection_kind() == ConnectionKind::Tds
            && let Some(server) = part(3)
            && !self.is_this_server(profile, known, &server).await?
        {
            // Its names are not those of the databases here.
            return Ok(Vec::new());
        }
        let connected = profile.database.as_deref().unwrap_or_default();
        let mut scopes = vec![Scope::default()];
        if tp.place.lists_one_schema() {
            let other = part(1).filter(|own| own != connected);
            if other.as_deref().is_some_and(Place::is_only_of_the_server) {
                return Ok(Vec::new());
            }
            if let Some(other) = other {
                let found = self.listed_databases(profile, known, &other).await?;
                let scope = |schema| Scope {
                    schema: Some(schema),
                    ..Scope::default()
                };
                scopes = found.into_iter().map(scope).collect();
            }
        } else if tp.place.lists_one_database()
            && let Some(database) = part(2).filter(|own| !own.eq_ignore_ascii_case(connected))
        {
            let found = self.listed_databases(profile, known, &database).await?;
            let scope = |database| Scope {
                database,
                schema: None,
            };
            scopes = found.into_iter().map(scope).collect();
        }
        let mut all = Vec::new();
        for scope in scopes {
            let names = known
                .names
                .lock()
                .unwrap()
                .entry(scope.clone())
                .or_insert_with(|| {
                    Arc::new(Names {
                        elsewhere: Some(scope.database.clone()).filter(|own| !own.is_empty()),
                        scope,
                        ..Names::default()
                    })
                })
                .clone();
            self.read_lists(profile, &names).await?;
            all.push(names);
        }
        Ok(all)
    }

    async fn read_lists(&self, profile: &ConnectionProfile, names: &Names) -> Result<(), String> {
        let metadata = &self.metadata;
        let Scope { database, schema } = &names.scope;
        let db = database_of(profile, database);
        let schema = schema.as_deref();
        tokio::try_join!(
            names.views.get_or_try_init(|| async {
                listed("its views", metadata.list_views(profile, &db, schema).await)
            }),
            names.materialized.get_or_try_init(|| async {
                let list = metadata.list_materialized_views(profile, &db, schema);
                listed("its materialized views", list.await)
            }),
            names.synonyms.get_or_try_init(|| async {
                let list = metadata.list_synonyms(profile, &db, schema);
                listed("its synonyms", list.await)
            }),
        )?;
        Ok(())
    }

    /// The schemas that have a table, view or synonym called `name`.
    async fn schemas_of(
        &self,
        profile: &ConnectionProfile,
        names: &Names,
        name: &str,
    ) -> Result<Vec<String>, String> {
        let Scope { database, schema } = &names.scope;
        let tables = names
            .tables
            .get_or_try_init(|| async {
                let db = database_of(profile, database);
                let metadata = &self.metadata;
                let list = metadata.list_tables(profile, &db, schema.as_deref());
                listed("its tables", list.await)
            })
            .await?;
        Ok(tables
            .iter()
            .chain(names.views())
            .chain(names.synonyms())
            .filter(|node| is(node, name))
            .map(|node| node.schema.clone().unwrap_or_default())
            .collect())
    }

    /// Whether a rule without a dot covers a schema or database that exists.
    async fn has_a_denied_schema(
        &self,
        tp: &TableRules,
        profile: &ConnectionProfile,
        known: &Known,
        names: &Names,
    ) -> Result<bool, String> {
        if !tp.has_a_rule_without_a_dot() {
            return Ok(false);
        }
        let schemas = names
            .schemas
            .get_or_try_init(|| async {
                let db = database_of(profile, &names.scope.database);
                let list = self.metadata.list_schemas(profile, &db);
                listed("its schemas", list.await)
            })
            .await?;
        if schemas.iter().any(|own| tp.denies_place(own)) {
            return Ok(true);
        }
        let databases = self.databases(profile, known).await?;
        Ok(databases.iter().any(|own| tp.denies_place(own)))
    }

    /// The text of a view, if the server shows it.
    async fn definition(
        &self,
        profile: &ConnectionProfile,
        names: &Names,
        view: &Object,
    ) -> Result<Option<String>, String> {
        let mut read = names.definitions.lock().await;
        if let Some(text) = read.get(view) {
            return Ok(text.clone());
        }
        let db = database_of(profile, &names.scope.database);
        let query = MetadataQuery::ObjectDefinition {
            schema: view.0.clone(),
            object: view.1.clone(),
        };
        let metadata = &self.metadata;
        let text = match metadata.object_definition_text(profile, &db, &query).await {
            Err(error) if hides(profile.database_type.connection_kind(), &error) => None,
            // Without the error: it can name a view inside the one asked for.
            Err(_) => {
                return Err(format!(
                    "{START} the database did not give the definition of a view, so it is not \
                     known which tables this reads. Try again, or tell the user"
                ));
            }
            Ok(text) => text,
        };
        // MySQL leaves out what comes after `AS`.
        let text = text.filter(|text| !text.trim_end().ends_with("` AS"));
        read.insert(view.clone(), text.clone());
        Ok(text)
    }

    /// The tables that the server itself lists for a view.
    async fn listed_reads<'a>(
        &self,
        profile: &ConnectionProfile,
        names: &'a Names,
        view: &Object,
    ) -> &'a [Object] {
        let keeps_them = match profile.database_type.connection_kind() {
            ConnectionKind::PostgresWire => profile.database_type != DatabaseType::CockroachDb,
            ConnectionKind::RedshiftWire => true,
            _ => false,
        };
        if !keeps_them {
            return &[];
        }
        let all = names
            .reads
            .get_or_init(|| async {
                let rows = self.rows(profile, POSTGRES_READS, MAX_READS).await;
                // Without them every schema that has the name counts.
                let Ok((_, rows, false)) = rows else {
                    return HashMap::new();
                };
                let mut all: HashMap<Object, Vec<Object>> = HashMap::new();
                for row in rows {
                    let cells: Vec<String> = row
                        .into_iter()
                        .filter_map(|cell| match cell {
                            CellValue::String(text) => Some(text),
                            _ => None,
                        })
                        .collect();
                    if let Ok([schema, view, of, table]) = <[String; 4]>::try_from(cells) {
                        all.entry((schema, view)).or_default().push((of, table));
                    }
                }
                all
            })
            .await;
        all.get(view).map(Vec::as_slice).unwrap_or_default()
    }

    /// The tables that `definition` reads, each with the schemas it can be in
    /// there. `None`: one of them is denied, or may be. Which one is not said,
    /// because the agent did not name it.
    async fn tables_inside(
        &self,
        (tp, profile, known, names): (&TableRules, &ConnectionProfile, &Known, &Names),
        definition: &str,
        own: Option<&str>,
        listed: &[Object],
    ) -> Result<Option<Vec<Named>>, String> {
        let in_schema = |schema: &str, name: &str| Named {
            parts: names.in_full(vec![schema.to_string(), name.to_string()]),
            wildcard: false,
            only_deny: false,
        };
        let mut found: Vec<Named> = Vec::new();
        for (schema, name) in listed {
            found.push(in_schema(schema, name));
        }
        if found.iter().any(|table| tp.denies(table)) {
            return Ok(None);
        }
        let Ok(reads) = table_reader::read_view(profile.database_type, definition) else {
            // Not in a form that the parser knows: any mention counts.
            if tp.denied_mention(definition).is_some() {
                return Ok(None);
            }
            // Which name is a table without its schema is not known.
            if listed.is_empty()
                && (tp.denies_a_whole_schema()
                    || self.has_a_denied_schema(tp, profile, known, names).await?)
            {
                return Ok(None);
            }
            return Ok(Some(found));
        };
        for mut table in reads.tables {
            let bare = <[String; 1]>::try_from(table.parts.clone());
            table.parts = names.in_full(table.parts);
            let Ok([name]) = &bare else {
                if tp.denies(&table) {
                    return Ok(None);
                }
                found.push(table);
                continue;
            };
            let mut schemas: Vec<String> = listed
                .iter()
                .filter(|(_, own)| own.eq_ignore_ascii_case(name))
                .map(|(schema, _)| schema.clone())
                .collect();
            if schemas.is_empty() {
                schemas = self.schemas_of(profile, names, name).await?;
                schemas = tp.place.schemas_inside(own.unwrap_or_default(), schemas);
            }
            schemas.retain(|schema| !schema.is_empty());
            if schemas.is_empty() {
                if tp.may_deny(&table) {
                    return Ok(None);
                }
                found.push(table);
                continue;
            }
            for schema in schemas {
                let table = in_schema(&schema, name);
                if tp.denies(&table) {
                    return Ok(None);
                }
                found.push(table);
            }
        }
        Ok(Some(found))
    }

    /// The part of the check that takes the database's own lists: which
    /// schema a name without one is in, and what the views among `named`
    /// read. A view whose definition the server does not show passes.
    async fn check_by_catalog(
        &self,
        tp: &TableRules,
        profile: &ConnectionProfile,
        open: Vec<(Named, Ruling)>,
        named: &[Named],
        used: &[String],
    ) -> Result<(), String> {
        if open.is_empty() && (tp.policy.deny.is_empty() || named.is_empty()) {
            return Ok(());
        }
        let mut named = named.to_vec();
        for database in used {
            named.extend(tp.place.after_use(database, &named));
        }
        let known = self.known(profile);
        let checked = Box::pin(self.look_up((tp, profile, &known), open, named));
        let done = tokio::time::timeout(TIME, checked).await;
        self.keep(profile, &known, done.is_ok());
        done.unwrap_or_else(|_| {
            Err(format!(
                "{START} the database took too long to say which tables this reads. Try again \
                 soon: the answers that are complete are kept for two minutes. If that does not \
                 help, tell the user"
            ))
        })
    }

    async fn look_up(
        &self,
        (tp, profile, known): (&TableRules, &ConnectionProfile, &Known),
        open: Vec<(Named, Ruling)>,
        named: Vec<Named>,
    ) -> Result<(), String> {
        for (table, ruling) in open {
            let Ruling::Depends { why, sure } = ruling else {
                continue;
            };
            let schemas = match table.parts.as_slice() {
                [name] => {
                    let mut schemas = Vec::new();
                    for names in self.names(tp, profile, known, &table).await? {
                        schemas.extend(self.schemas_of(profile, &names, name).await?);
                    }
                    schemas
                }
                _ => Vec::new(),
            };
            let fine = if schemas.is_empty() {
                !sure
            } else {
                schemas
                    .iter()
                    .all(|schema| tp.on_in_schema(&table, schema) == Ruling::Fine)
            };
            if !fine {
                return Err(why);
            }
        }
        if tp.policy.deny.is_empty() {
            return Ok(());
        }
        let mut seen = HashSet::new();
        let mut windows = HashSet::new();
        // Each with the name that the agent wrote: a refusal says no other.
        let mut left: Vec<(Named, String)> = named
            .into_iter()
            .map(|table| {
                let written = table.text();
                (table, written)
            })
            .collect();
        while let Some((table, written)) = left.pop() {
            let inside = |more: Vec<Named>| {
                let written = written.clone();
                more.into_iter().map(move |table| (table, written.clone()))
            };
            let mut parts = table.parts.iter().rev();
            let name = parts.next().map(String::as_str).unwrap_or_default();
            let schema = parts.next().filter(|schema| !schema.is_empty());
            let fits = |node: &&MetadataNode| {
                is(node, name)
                    && schema.is_none_or(|schema| {
                        let own = node.schema.as_deref();
                        own.is_none_or(|own| own.eq_ignore_ascii_case(schema))
                    })
            };
            let object = |node: &MetadataNode| {
                let schema = node.schema.clone().unwrap_or_default();
                (schema, node.name.clone())
            };
            let names = self.names(tp, profile, known, &table).await;
            // The error can name a table or a database inside a view.
            let names = names.map_err(|why| {
                if table.text() == written {
                    return why;
                }
                format!(
                    "{START} SQLLY could not look up everything that `{written}` reads. Try \
                     again, or tell the user"
                )
            })?;
            if profile.database_type.connection_kind() == ConnectionKind::ClickHouseHttp {
                let own = profile.database.as_deref();
                let database = schema.map(String::as_str).or(own);
                let all = self.clickhouse_tables(profile, known).await?;
                for window in all.windows(database.filter(|own| !own.is_empty()), name) {
                    if !windows.insert(window.own) {
                        continue;
                    }
                    let Some(reads) = window.reads else {
                        return Err(format!(
                            "{START} `{written}` shows rows from elsewhere (table engine {}), and \
                             it is not known from which table. Read that table itself",
                            window.engine
                        ));
                    };
                    let table = |(database, name): &(String, String)| Named {
                        parts: vec![database.clone(), name.clone()],
                        wildcard: false,
                        only_deny: false,
                    };
                    if reads.iter().any(|one| tp.denies(&table(one))) {
                        return Err(format!(
                            "refused: `{written}` shows rows of a table that is denied by the MCP \
                             table policy"
                        ));
                    }
                    // One that this login does not see here is known by its
                    // name alone.
                    let here = reads.iter().filter(|one| all.has(one));
                    left.extend(inside(here.map(table).collect()));
                }
            }
            for names in names {
                let place = (tp, profile, known, &*names);
                for synonym in names.synonyms().filter(fits) {
                    let target = synonym.detail.as_deref().unwrap_or_default();
                    if target.is_empty() || !seen.insert((names.scope.clone(), object(synonym))) {
                        continue;
                    }
                    let target = format!("SELECT * FROM {target}");
                    let own = synonym.schema.as_deref();
                    match self.tables_inside(place, &target, own, &[]).await? {
                        Some(more) => left.extend(inside(more)),
                        None => {
                            return Err(format!(
                                "refused: `{written}` stands for a table that is denied by the MCP \
                                 table policy"
                            ));
                        }
                    }
                }
                for view in names.views().filter(fits) {
                    let own = object(view);
                    if !seen.insert((names.scope.clone(), own.clone())) {
                        continue;
                    }
                    if seen.len() > MAX_VIEWS {
                        return Err(format!(
                            "{START} `{written}` reads too many views to check. Read the \
                             tables themselves"
                        ));
                    }
                    let text = self.definition(profile, &names, &own).await?;
                    let listed = self.listed_reads(profile, &names, &own).await;
                    let text = text.unwrap_or_default();
                    let schema = view.schema.as_deref();
                    // A view can read a view.
                    match self.tables_inside(place, &text, schema, listed).await? {
                        Some(more) => left.extend(inside(more)),
                        None => {
                            return Err(format!(
                                "refused: the view `{written}` reads a table that is denied by \
                                 the MCP table policy, or that may be"
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
