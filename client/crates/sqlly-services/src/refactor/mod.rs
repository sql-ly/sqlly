//! Rename a table or column everywhere it is used.
//!
//! [`resolve`] decides which names in a text mean the target, [`dbt`] does the
//! same for dbt projects, [`script`] writes the database's migration script,
//! [`ipynb`] edits Jupyter files and [`apply`] changes files, all or none. This
//! module reads the database.

pub mod apply;
pub mod dbt;
pub mod ipynb;
pub mod resolve;
pub mod script;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;

use sqlly_core::warehouse::WarehouseSettings;
use sqlly_core::{ConnectionKind, ConnectionProfile, DatabaseType, DisplayMessage, ObjectKind};
use sqlly_intel::intellisense::{ClickedRole, NavigationTarget, RoutineKind};
use sqlly_intel::metadata::MetadataQuery;
use sqlly_lang::sqlmodel::Dialect;
use tokio_util::sync::CancellationToken;

use crate::Services;
use crate::alter::TableSnapshot;
use crate::ddl::{DdlSourceKind, collect_rows, fetch_ddl_document};
use crate::metadata::cell_to_string;
use crate::table_snapshot::load_table_snapshot;
use crate::tool_read::{ReadError, read_table};

use resolve::{Catalog, Certainty, Found, Reading, Target, Why, find, stored_key};
use script::{ObjectText, follows_by_itself, quoted_path};

/// Definitions read before the scan stops and says it is partial.
pub const MAX_OBJECTS: usize = 3_000;

/// What the database holds that a rename touches.
#[derive(Clone, Debug)]
pub struct DatabaseScan {
    /// The target, with the schema filled in when the caller left it out.
    pub target: Target,
    /// The name belongs to a view, which is not renamed here.
    pub view: bool,
    pub catalog: Catalog,
    /// The table's structure; `None` when it could not be read.
    pub snapshot: Option<TableSnapshot>,
    /// Objects with at least one match.
    pub objects: Vec<ScannedObject>,
    /// What could not be read, with the reason.
    pub unread: Vec<(String, DisplayMessage)>,
    pub checked: usize,
    /// More objects exist than were read.
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct ScannedObject {
    pub object: ObjectText,
    pub found: Vec<Found>,
}

/// Why the new name cannot be used as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Collision {
    Empty,
    /// The same name, by the engine's own comparison and spelling.
    Unchanged,
    /// Another table or view of the schema has it.
    Table,
    /// Another column of the table has it.
    Column,
    /// The table or column is not in the database.
    Missing,
}

/// Check the new name against the catalog.
pub fn collision(target: &Target, catalog: &Catalog) -> Option<Collision> {
    let db = target.db;
    if target.new_name.trim().is_empty() {
        return Some(Collision::Empty);
    }
    let Some(columns) = catalog.columns(db, &target.schema, &target.table) else {
        return Some(Collision::Missing);
    };
    let new = stored_key(db, &target.new_name);
    let old = stored_key(db, target.old_name());
    if target.new_name == target.old_name() {
        return Some(Collision::Unchanged);
    }
    if let Some(column) = &target.column {
        if !columns.contains(&stored_key(db, column)) {
            return Some(Collision::Missing);
        }
        return (new != old && columns.contains(&new)).then_some(Collision::Column);
    }
    (new != old
        && catalog
            .columns(db, &target.schema, &target.new_name)
            .is_some())
    .then_some(Collision::Table)
}

/// `text` with `edits` made. Edits that overlap an earlier one are skipped.
pub fn splice<'e>(
    text: &str,
    edits: impl IntoIterator<Item = (&'e Range<usize>, &'e str)>,
) -> String {
    let mut edits: Vec<_> = edits.into_iter().collect();
    edits.sort_by_key(|(span, _)| (span.start, span.end));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (span, new) in edits {
        let Some(between) = text.get(at..span.start) else {
            continue;
        };
        if text.get(span.clone()).is_none() {
            continue;
        }
        out.push_str(between);
        out.push_str(new);
        at = span.end;
    }
    out.push_str(text.get(at..).unwrap_or_default());
    out
}

/// The query that names the schema unqualified names are read in.
fn current_schema_sql(db: DatabaseType) -> Option<&'static str> {
    match db.connection_kind() {
        ConnectionKind::Tds => Some("SELECT SCHEMA_NAME() AS name"),
        ConnectionKind::PostgresWire
        | ConnectionKind::RedshiftWire
        | ConnectionKind::DuckDbFile => Some("SELECT current_schema() AS name"),
        ConnectionKind::OracleNet => {
            Some("SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') AS name FROM DUAL")
        }
        _ => None,
    }
}

/// The schema unqualified names are read in on engines that are not asked.
/// `None` when nothing says which it is.
fn stated_schema(profile: &ConnectionProfile, database: &str) -> Option<String> {
    let schema = match profile.database_type.connection_kind() {
        // The schema of these engines is the database itself.
        ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp => database,
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => "main",
        ConnectionKind::SnowflakeHttp => match &profile.warehouse {
            Some(WarehouseSettings::Snowflake(settings)) => settings.schema.as_deref()?,
            _ => return None,
        },
        _ => return None,
    };
    let schema = schema.trim();
    (!schema.is_empty()).then(|| schema.to_string())
}

/// The queries that list every routine once per version, on the engines whose
/// definition is read by name alone.
fn routine_versions(db: DatabaseType, database: &str) -> Vec<String> {
    match db.connection_kind() {
        ConnectionKind::SnowflakeHttp if !database.is_empty() => ["PROCEDURES", "USER FUNCTIONS"]
            .map(|what| format!("SHOW {what} IN DATABASE {}", db.quote_identifier(database)))
            .to_vec(),
        ConnectionKind::DuckDbFile => vec!["SELECT schema_name, function_name AS name FROM duckdb_functions() WHERE database_name = current_database() AND NOT internal AND function_type IN ('macro', 'table_macro')".to_string()],
        ConnectionKind::RedshiftWire => vec!["SELECT n.nspname AS schema_name, p.proname AS name FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')".to_string()],
        _ => Vec::new(),
    }
}

/// Schema and name of the routines that exist more than once.
async fn overloaded(
    services: &Services,
    here: &ConnectionProfile,
    database: &str,
    cancel: &CancellationToken,
) -> Result<HashSet<(String, String)>, ReadError> {
    let mut seen = HashSet::new();
    let mut twice = HashSet::new();
    for sql in routine_versions(here.database_type, database) {
        let table = read_table(services.queries.clone(), here, &sql, MAX_NAMES, cancel).await?;
        if table.truncated {
            return Err(ReadError::EndedEarly);
        }
        for row in 0..table.rows.len() {
            let text = |name: &str| table.text(row, &[name]).unwrap_or_default();
            let key = (text("schema_name"), text("name"));
            if !seen.insert(key.clone()) {
                twice.insert(key);
            }
        }
    }
    Ok(twice)
}

fn said(error: impl ToString) -> DisplayMessage {
    DisplayMessage::raw(error.to_string())
}

/// Trigger functions and the tables whose triggers call them.
const PG_TRIGGER_TABLES: &str = "SELECT fn.nspname AS function_schema, p.proname AS function_name, n.nspname AS table_schema, c.relname AS table_name FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid JOIN pg_catalog.pg_namespace fn ON fn.oid = p.pronamespace JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE NOT t.tgisinternal";

/// SQL Server modules made with one of the two settings off.
const TDS_SETTINGS_OFF: &str = "SELECT s.name AS schema_name, o.name AS object_name, CAST(m.uses_quoted_identifier AS int) AS quoted_identifier, CAST(m.uses_ansi_nulls AS int) AS ansi_nulls FROM sys.sql_modules m JOIN sys.objects o ON o.object_id = m.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE m.uses_quoted_identifier = 0 OR m.uses_ansi_nulls = 0";

/// Rows read of a list that only needs names.
const MAX_NAMES: usize = 100_000;

/// The partitions and children of a PostgreSQL table, at any depth. A renamed
/// column gets its new name in them too.
fn pg_children(schema: &str, table: &str) -> String {
    format!(
        "WITH RECURSIVE tree(oid) AS (SELECT c.oid FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = '{}' AND c.relname = '{}' UNION SELECT i.inhrelid FROM pg_catalog.pg_inherits i JOIN tree ON i.inhparent = tree.oid) SELECT n.nspname AS schema_name, c.relname AS object_name FROM tree JOIN pg_catalog.pg_class c ON c.oid = tree.oid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace",
        schema.replace('\'', "''"),
        table.replace('\'', "''")
    )
}

/// `profile` on the searched database.
fn on_database(profile: &ConnectionProfile, database: &str) -> ConnectionProfile {
    let mut here = profile.clone();
    if !database.is_empty() {
        here.database = Some(database.to_string());
    }
    here
}

/// The settings that are off, by schema and name; empty on other engines.
async fn settings_off(
    services: &Services,
    here: &ConnectionProfile,
    cancel: &CancellationToken,
) -> Result<HashMap<(String, String), Vec<&'static str>>, ReadError> {
    let mut out = HashMap::new();
    if here.database_type.connection_kind() != ConnectionKind::Tds {
        return Ok(out);
    }
    let queries = services.queries.clone();
    let table = read_table(queries, here, TDS_SETTINGS_OFF, MAX_NAMES, cancel).await?;
    if table.truncated {
        return Err(ReadError::EndedEarly);
    }
    for row in 0..table.rows.len() {
        let text = |name: &str| table.text(row, &[name]).unwrap_or_default();
        let off = [
            ("quoted_identifier", "QUOTED_IDENTIFIER"),
            ("ansi_nulls", "ANSI_NULLS"),
        ]
        .into_iter()
        .filter(|(column, _)| table.integer(row, &[*column]) == Some(0))
        .map(|(_, setting)| setting)
        .collect();
        out.insert((text("schema_name"), text("object_name")), off);
    }
    Ok(out)
}

/// A synonym as text: the server only keeps its parts.
fn synonym(db: DatabaseType, schema: String, name: String, base: &str) -> ObjectText {
    let path = quoted_path(db, &[&schema, &name]);
    ObjectText {
        kind: ObjectKind::Synonym,
        schema,
        name,
        text: format!("CREATE SYNONYM {path} FOR {base};"),
        off: Vec::new(),
    }
}

fn navigation(kind: &ObjectKind, schema: &str, name: &str) -> NavigationTarget {
    let (kind, clicked) = match kind {
        ObjectKind::StoredProcedure => (RoutineKind::Procedure, ClickedRole::Procedure),
        ObjectKind::View | ObjectKind::MaterializedView => {
            return NavigationTarget::Table {
                catalog: None,
                schema: schema.to_string(),
                name: name.to_string(),
                clicked: ClickedRole::View,
            };
        }
        _ => (RoutineKind::Function, ClickedRole::Function),
    };
    NavigationTarget::Routine {
        catalog: None,
        schema: schema.to_string(),
        name: name.to_string(),
        kind,
        clicked,
    }
}

/// The statement that shows how a MySQL object was made, and the column of
/// its answer that holds the text.
fn show_create(db: DatabaseType, kind: &ObjectKind, schema: &str, name: &str) -> (String, usize) {
    let (what, column) = match kind {
        ObjectKind::View | ObjectKind::MaterializedView => ("VIEW", 1),
        ObjectKind::StoredProcedure => ("PROCEDURE", 2),
        ObjectKind::Trigger => ("TRIGGER", 2),
        ObjectKind::Event => ("EVENT", 3),
        _ => ("FUNCTION", 2),
    };
    let path = quoted_path(db, &[schema, name]);
    (format!("SHOW CREATE {what} {path}"), column)
}

/// Every overload of a PostgreSQL function.
fn pg_overloads(schema: &str, name: &str) -> String {
    format!(
        "SELECT pg_catalog.pg_get_functiondef(p.oid) AS definition FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = '{}' AND p.proname = '{}' AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_aggregate a WHERE a.aggfnoid = p.oid) ORDER BY p.oid",
        schema.replace('\'', "''"),
        name.replace('\'', "''")
    )
}

/// The definitions the server holds for one name: none when it shows none,
/// several for an overloaded PostgreSQL function. `here` is `profile` on the
/// searched database.
async fn definitions(
    services: &Services,
    profile: &ConnectionProfile,
    here: &ConnectionProfile,
    database: &str,
    kind: &ObjectKind,
    schema: &str,
    name: &str,
) -> Result<Vec<String>, String> {
    let db = profile.database_type;
    let queries = services.queries.as_ref();
    match db.connection_kind() {
        // The catalog tables leave out DEFINER, SQL SECURITY and more, which
        // recreating the object from them would lose.
        ConnectionKind::MySqlWire => {
            let (sql, column) = show_create(db, kind, schema, name);
            let rows = collect_rows(queries, here.clone(), &sql)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(rows
                .into_iter()
                .next()
                .and_then(|row| cell_to_string(row.into_iter().nth(column)))
                .map(|text| format!("{};", text.trim_end()))
                .into_iter()
                .collect());
        }
        ConnectionKind::PostgresWire => {
            // No other reader: that one finds a single overload, or puts the
            // text together itself.
            let rows = collect_rows(queries, here.clone(), &pg_overloads(schema, name))
                .await
                .map_err(|e| e.to_string())?;
            return Ok(rows
                .into_iter()
                .filter_map(|row| cell_to_string(row.into_iter().next()))
                .map(|text| format!("{};", text.trim_end()))
                .collect());
        }
        _ => {}
    }
    if *kind == ObjectKind::Trigger {
        let query = MetadataQuery::TriggerDefinition {
            schema: schema.to_string(),
            name: name.to_string(),
        };
        let text = services
            .metadata
            .object_definition_text(profile, database, &query)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(text.into_iter().collect());
    }
    let target = navigation(kind, schema, name);
    let document = fetch_ddl_document(queries, profile, database, &target)
        .await
        .map_err(|e| e.to_string())?;
    match document.error {
        Some(error) => Err(error),
        // For an encrypted view the reader makes up a CREATE TABLE.
        None => Ok(document
            .sources
            .into_iter()
            .filter(|s| s.kind == DdlSourceKind::Server)
            .take(1)
            .map(|s| s.body)
            .collect()),
    }
}

/// Wait for `work` unless the caller gives up first.
async fn unless<T>(
    cancel: &CancellationToken,
    work: impl Future<Output = T>,
) -> Result<T, ReadError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ReadError::Cancelled),
        done = work => Ok(done),
    }
}

/// Read the catalog, the table's structure and every definition that could
/// name the target. Only catalog reads; the target database is not changed.
pub async fn scan_database(
    services: Services,
    profile: ConnectionProfile,
    mut target: Target,
    cancel: CancellationToken,
) -> Result<DatabaseScan, ReadError> {
    let db = target.db;
    let database = target.database.clone();
    let here = on_database(&profile, &database);
    let metadata = services.metadata.as_ref();
    let rows = unless(&cancel, metadata.list_all_columns(&profile, &database))
        .await?
        .map_err(|e| ReadError::Failed(e.to_string()))?;

    let mut current = stated_schema(&profile, &database);
    if let Some(sql) = current_schema_sql(db) {
        match read_table(services.queries.clone(), &here, sql, 1, &cancel).await {
            Ok(table) => current = table.text(0, &["name"]),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            // Names without a schema then stay unproven.
            Err(_) => {}
        }
    }
    if target.schema.is_empty() {
        // Only a proposal, which the preview shows. Texts are read by `current`.
        let usual = || db.default_schema().map(str::to_string);
        target.schema = current.clone().or_else(usual).unwrap_or_default();
    }
    let schemas: BTreeSet<String> = rows.iter().map(|r| r.schema.clone()).collect();
    let mut catalog = Catalog::new(
        db,
        current.as_deref(),
        rows.into_iter().map(|r| (r.schema, r.object, r.column)),
    );

    let connection = db.connection_kind();
    let mut unread = Vec::new();
    let schema = (!target.schema.is_empty()).then_some(target.schema.as_str());
    let snapshot = unless(
        &cancel,
        load_table_snapshot(
            services.queries.as_ref(),
            &profile,
            &database,
            schema,
            &target.table,
        ),
    )
    .await?;
    let snapshot = match snapshot {
        Ok(snapshot) => Some(snapshot),
        Err(e) => {
            unread.push((target.table.clone(), said(e)));
            None
        }
    };

    if let Some(column) = &target.column {
        // These take the new column name with the table.
        if connection == ConnectionKind::PostgresWire {
            let sql = pg_children(&target.schema, &target.table);
            match read_table(services.queries.clone(), &here, &sql, MAX_NAMES, &cancel).await {
                Ok(table) => {
                    for row in 0..table.rows.len() {
                        let text = |name: &str| table.text(row, &[name]).unwrap_or_default();
                        catalog.mark_unclear(db, &text("schema_name"), &text("object_name"));
                    }
                    if table.truncated {
                        unread.push(("partitions".to_string(), said("")));
                    }
                }
                Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
                Err(e) => unread.push(("partitions".to_string(), said(e))),
            }
        }
        if matches!(
            connection,
            ConnectionKind::SqliteFile | ConnectionKind::HranaHttp
        ) {
            let old = stored_key(db, column);
            for view in snapshot.iter().flat_map(|s| &s.dependent_views) {
                let has = catalog
                    .columns(db, &target.schema, &view.name)
                    .is_some_and(|columns| columns.contains(&old));
                if has {
                    catalog.mark_unclear(db, &target.schema, &view.name);
                }
            }
        }
    }

    let is_target = |schema: Option<&str>, name: &str| {
        stored_key(db, name) == stored_key(db, &target.table)
            && schema.is_none_or(|s| stored_key(db, s) == stored_key(db, &target.schema))
    };
    let mut view = false;
    // Which definitions to read.
    let mut wanted: BTreeSet<(u8, String, String)> = BTreeSet::new();
    let mut kinds: Vec<ObjectKind> = Vec::new();
    let mut want = |kind: ObjectKind, schema: String, name: String| {
        if follows_by_itself(db, &kind) {
            return;
        }
        let index = kinds.iter().position(|k| *k == kind).unwrap_or_else(|| {
            kinds.push(kind);
            kinds.len() - 1
        });
        wanted.insert((index as u8, schema, name));
    };
    let views = unless(&cancel, metadata.list_views(&profile, &database, None)).await?;
    let materialized = unless(
        &cancel,
        metadata.list_materialized_views(&profile, &database, None),
    )
    .await?;
    let routines = unless(
        &cancel,
        metadata.list_programmable_objects(&profile, &database, None),
    )
    .await?;
    let versions = match overloaded(&services, &here, &database, &cancel).await {
        Ok(versions) => versions,
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        Err(e) => {
            unread.push(("procedures and functions".to_string(), said(e)));
            HashSet::new()
        }
    };
    let mut skipped = BTreeSet::new();
    for (list, fallback) in [
        (views, Some(ObjectKind::View)),
        (materialized, Some(ObjectKind::MaterializedView)),
        (routines, None),
    ] {
        match list {
            Ok(nodes) => {
                for node in nodes {
                    if fallback.is_some() && is_target(node.schema.as_deref(), &node.name) {
                        view = true;
                    }
                    let kind = fallback.clone().unwrap_or(node.kind);
                    let key = (node.schema.unwrap_or_default(), node.name);
                    if fallback.is_none() && versions.contains(&key) {
                        skipped.insert(key);
                    } else {
                        want(kind, key.0, key.1);
                    }
                }
            }
            Err(sqlly_core::StudioError::NotImplemented(_)) => {}
            Err(e) => unread.push((
                match fallback {
                    Some(ObjectKind::View) => "views",
                    Some(_) => "materialized views",
                    None => "procedures and functions",
                }
                .to_string(),
                said(e),
            )),
        }
    }
    for (schema, name) in skipped {
        unread.push((
            format!("{schema}.{name}"),
            DisplayMessage::new(
                "services.refactor.overloaded",
                "It exists more than once with different parameters, and only one of them can be read here. Check them yourself.",
            ),
        ));
    }
    // SQL Server lists triggers with the routines.
    if db.connection_kind() != ConnectionKind::Tds && !follows_by_itself(db, &ObjectKind::Trigger) {
        for schema in &schemas {
            let query = MetadataQuery::DatabaseTriggers {
                schema: Some(schema.clone()),
            };
            let rows = unless(
                &cancel,
                metadata.run_metadata_query(&profile, &database, &query),
            )
            .await?;
            match rows {
                Ok(rows) => {
                    for row in rows {
                        let text = |i: usize| match row.get(i) {
                            Some(sqlly_core::CellValue::String(s)) => Some(s.clone()),
                            _ => None,
                        };
                        if let Some(name) = text(1) {
                            want(ObjectKind::Trigger, text(0).unwrap_or_default(), name);
                        }
                    }
                }
                Err(sqlly_core::StudioError::NotImplemented(_)) => break,
                Err(e) => {
                    unread.push(("triggers".to_string(), said(e)));
                    break;
                }
            }
        }
    }

    let mut synonyms = Vec::new();
    let lists = [
        (
            connection == ConnectionKind::MySqlWire,
            "events",
            MetadataQuery::Events {
                schema: Some(database.clone()),
            },
        ),
        (
            connection == ConnectionKind::Tds || db.family() == Dialect::Oracle,
            "synonyms",
            MetadataQuery::Synonyms { schema: None },
        ),
    ];
    for (read, what, query) in lists {
        if !read {
            continue;
        }
        let rows = unless(
            &cancel,
            metadata.run_metadata_query(&profile, &database, &query),
        )
        .await?;
        match rows {
            Ok(rows) => {
                for row in rows {
                    let mut cells = row.into_iter();
                    let schema = cell_to_string(cells.next()).unwrap_or_default();
                    let Some(name) = cell_to_string(cells.next()) else {
                        continue;
                    };
                    if what == "events" {
                        want(ObjectKind::Event, schema, name);
                    } else if let Some(base) = cell_to_string(cells.next()) {
                        catalog.mark_unclear(db, &schema, &name);
                        // Only the table's name is in a synonym.
                        if target.column.is_none() {
                            synonyms.push(synonym(db, schema, name, &base));
                        }
                    }
                }
            }
            Err(sqlly_core::StudioError::NotImplemented(_)) => {}
            Err(e) => unread.push((what.to_string(), said(e))),
        }
    }

    let mut trigger_tables: HashMap<(String, String), BTreeSet<(String, String)>> = HashMap::new();
    if db.connection_kind() == ConnectionKind::PostgresWire {
        match read_table(
            services.queries.clone(),
            &here,
            PG_TRIGGER_TABLES,
            MAX_OBJECTS,
            &cancel,
        )
        .await
        {
            Ok(table) if !table.truncated => {
                for row in 0..table.rows.len() {
                    let text = |name: &str| table.text(row, &[name]).unwrap_or_default();
                    trigger_tables
                        .entry((text("function_schema"), text("function_name")))
                        .or_default()
                        .insert((text("table_schema"), text("table_name")));
                }
            }
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            // Without it `NEW.column` stays unproven.
            _ => {}
        }
    }

    let off = match settings_off(&services, &here, &cancel).await {
        Ok(off) => off,
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        Err(e) => {
            let what = "QUOTED_IDENTIFIER, ANSI_NULLS".to_string();
            unread.push((what, said(e)));
            HashMap::new()
        }
    };

    let truncated = wanted.len() > MAX_OBJECTS;
    let mut objects = Vec::new();
    let mut checked = 0;
    for (kind, schema, name) in wanted.into_iter().take(MAX_OBJECTS) {
        let kind = kinds[usize::from(kind)].clone();
        let texts = unless(
            &cancel,
            definitions(&services, &profile, &here, &database, &kind, &schema, &name),
        )
        .await?;
        let key = (schema.clone(), name.clone());
        let object = |text: String| ObjectText {
            kind: kind.clone(),
            schema: schema.clone(),
            name: name.clone(),
            text,
            off: off.get(&key).cloned().unwrap_or_default(),
        };
        match texts {
            Ok(texts) if texts.iter().any(|t| !t.trim().is_empty()) => {
                checked += 1;
                for text in texts {
                    let object = object(text);
                    let found = find_in_object(&object, &target, &catalog, &trigger_tables);
                    if !found.is_empty() {
                        objects.push(ScannedObject { object, found });
                    }
                }
            }
            Ok(_) => unread.push((object(String::new()).label(), said(""))),
            Err(e) => unread.push((object(String::new()).label(), said(e))),
        }
    }
    for object in synonyms {
        checked += 1;
        let found = find_in_object(&object, &target, &catalog, &trigger_tables);
        if !found.is_empty() {
            objects.push(ScannedObject { object, found });
        }
    }
    Ok(DatabaseScan {
        target,
        view,
        catalog,
        snapshot,
        objects,
        unread,
        checked,
        truncated,
    })
}

/// What became of the scanned objects since they were read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recheck {
    Same,
    /// The table or column is gone, or its new name is taken.
    Blocked(Collision),
    /// These differ, are gone, or cannot be read.
    Changed(Vec<String>),
}

/// Read again what a script is about to replace. `objects` and `snapshot` are
/// as the scan found them; a script from older text would undo later changes.
pub async fn recheck(
    services: Services,
    profile: ConnectionProfile,
    target: Target,
    snapshot: Option<TableSnapshot>,
    objects: Vec<ObjectText>,
    cancel: CancellationToken,
) -> Result<Recheck, ReadError> {
    let db = target.db;
    let database = target.database.clone();
    let here = on_database(&profile, &database);
    let metadata = services.metadata.as_ref();
    let rows = unless(&cancel, metadata.list_all_columns(&profile, &database))
        .await?
        .map_err(|e| ReadError::Failed(e.to_string()))?;
    let rows = rows.into_iter().map(|r| (r.schema, r.object, r.column));
    if let Some(collision) = collision(&target, &Catalog::new(db, None, rows)) {
        return Ok(Recheck::Blocked(collision));
    }

    let mut changed = Vec::new();
    // Some engines restate the whole column to rename it.
    if target.column.is_some()
        && let Some(before) = &snapshot
    {
        let schema = (!target.schema.is_empty()).then_some(target.schema.as_str());
        let now = load_table_snapshot(
            services.queries.as_ref(),
            &profile,
            &database,
            schema,
            &target.table,
        );
        let same = unless(&cancel, now).await?.is_ok_and(|now| {
            now.columns == before.columns
                && now.column_extras == before.column_extras
                && now.column_comments == before.column_comments
        });
        if !same {
            changed.push(if target.schema.is_empty() {
                target.table.clone()
            } else {
                format!("{}.{}", target.schema, target.table)
            });
        }
    }

    let off = match settings_off(&services, &here, &cancel).await {
        Ok(off) => off,
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        Err(_) => HashMap::new(),
    };
    let mut synonyms = Vec::new();
    if objects.iter().any(|o| o.kind == ObjectKind::Synonym) {
        let query = MetadataQuery::Synonyms { schema: None };
        let rows = metadata.run_metadata_query(&profile, &database, &query);
        for row in unless(&cancel, rows).await?.unwrap_or_default() {
            let mut cells = row.into_iter();
            let schema = cell_to_string(cells.next()).unwrap_or_default();
            if let (Some(name), Some(base)) =
                (cell_to_string(cells.next()), cell_to_string(cells.next()))
            {
                synonyms.push(synonym(db, schema, name, &base));
            }
        }
    }
    for object in &objects {
        let same = if object.kind == ObjectKind::Synonym {
            synonyms.contains(object)
        } else {
            let (kind, schema, name) = (&object.kind, &object.schema, &object.name);
            let texts = unless(
                &cancel,
                definitions(&services, &profile, &here, &database, kind, schema, name),
            )
            .await?;
            let now = off.get(&(schema.clone(), name.clone()));
            texts.is_ok_and(|texts| texts.contains(&object.text))
                && now.cloned().unwrap_or_default() == object.off
        };
        let label = object.label();
        if !same && !changed.contains(&label) {
            changed.push(label);
        }
    }
    Ok(if changed.is_empty() {
        Recheck::Same
    } else {
        Recheck::Changed(changed)
    })
}

fn find_in_object(
    object: &ObjectText,
    target: &Target,
    catalog: &Catalog,
    trigger_tables: &HashMap<(String, String), BTreeSet<(String, String)>>,
) -> Vec<Found> {
    // One function can serve triggers on several tables; then `NEW` is open.
    let table = trigger_tables
        .get(&(object.schema.clone(), object.name.clone()))
        .filter(|tables| tables.len() == 1)
        .and_then(|tables| tables.first());
    // PostgreSQL routines read the search path of whoever calls them.
    let own_schema = target.db.connection_kind() == ConnectionKind::Tds
        || matches!(target.db, DatabaseType::Oracle | DatabaseType::Snowflake);
    let mut found = find(
        &object.text,
        target,
        catalog,
        Reading {
            keep_output: true,
            trigger_table: table.map(|(s, t)| (s.as_str(), t.as_str())),
            stand_ins: &[],
            module_schema: own_schema.then_some(object.schema.as_str()),
        },
    );
    // A view's own columns are fixed when it is made, except on SQL Server,
    // where a refresh renames them. A routine reads its `*` again each time.
    let view = matches!(object.kind, ObjectKind::View | ObjectKind::MaterializedView);
    if view && target.db.family() != Dialect::SqlServer {
        found.retain(|f| f.certainty != Certainty::Unproven(Why::Star));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(db: DatabaseType) -> Catalog {
        Catalog::new(
            db,
            Some("public"),
            [
                ("customers", "email"),
                ("customers", "name"),
                ("orders", "id"),
            ]
            .map(|(t, c)| ("public".to_string(), t.to_string(), c.to_string())),
        )
    }

    fn target(column: Option<&str>, new: &str) -> Target {
        Target {
            db: DatabaseType::Postgres,
            database: "app".into(),
            schema: "public".into(),
            table: "customers".into(),
            column: column.map(Into::into),
            new_name: new.into(),
        }
    }

    #[test]
    fn collisions_compare_names_the_way_the_engine_does() {
        let pg = catalog(DatabaseType::Postgres);
        let check = |column: Option<&str>, new: &str| collision(&target(column, new), &pg);
        assert_eq!(check(Some("email"), "name"), Some(Collision::Column));
        // A quoted "Name" is a different column on PostgreSQL.
        assert_eq!(check(Some("email"), "Name"), None);
        assert_eq!(check(None, "orders"), Some(Collision::Table));
        assert_eq!(check(Some("email"), " "), Some(Collision::Empty));
        assert_eq!(check(Some("email"), "email"), Some(Collision::Unchanged));
        assert_eq!(check(Some("gone"), "x"), Some(Collision::Missing));

        let db = DatabaseType::SqlServer;
        let mut tds = target(Some("email"), "NAME");
        tds.db = db;
        assert_eq!(collision(&tds, &catalog(db)), Some(Collision::Column));
        tds.new_name = "Email".into();
        assert_eq!(collision(&tds, &catalog(db)), None);
    }

    #[test]
    fn a_star_in_a_routine_is_listed_and_in_a_fixed_view_is_not() {
        let db = catalog(DatabaseType::Postgres);
        let find = |kind| {
            let object = ObjectText {
                kind,
                schema: "public".into(),
                name: "x".into(),
                text: "CREATE FUNCTION x() RETURNS SETOF customers AS $$ SELECT * FROM customers $$ LANGUAGE sql".into(),
                off: Vec::new(),
            };
            let target = target(Some("email"), "contact");
            find_in_object(&object, &target, &db, &HashMap::new()).len()
        };
        assert_eq!(find(ObjectKind::ScalarFunction), 1);
        assert_eq!(find(ObjectKind::View), 0);
    }

    #[test]
    fn a_synonym_of_the_table_is_listed_but_not_proven() {
        let object = ObjectText {
            kind: ObjectKind::Synonym,
            schema: "public".into(),
            name: "c".into(),
            text: "CREATE SYNONYM [public].[c] FOR [public].[customers];".into(),
            off: Vec::new(),
        };
        let mut target = target(None, "clients");
        target.db = DatabaseType::SqlServer;
        let db = catalog(DatabaseType::SqlServer);
        let found = find_in_object(&object, &target, &db, &HashMap::new());
        assert_eq!(found.len(), 1);
        assert_ne!(found[0].certainty, Certainty::Proven);
    }

    #[test]
    fn definitions_are_asked_for_by_quoted_name() {
        let show = |kind| show_create(DatabaseType::MySql, &kind, "sh`op", "v");
        assert_eq!(
            show(ObjectKind::View),
            ("SHOW CREATE VIEW `sh``op`.`v`".to_string(), 1)
        );
        assert_eq!(show(ObjectKind::Event).1, 3);
        assert!(pg_overloads("s", "it's").contains("p.proname = 'it''s'"));
    }

    #[test]
    fn splice_keeps_what_is_between_and_skips_overlaps() {
        let (a, b, c) = (0..1, 4..6, 5..7);
        assert_eq!(splice("a é bc", [(&a, "xx"), (&(2..4), "e")]), "xx e bc");
        assert_eq!(splice("0123456789", [(&c, "z"), (&b, "y")]), "0123y6789");
        assert_eq!(splice("ab", [(&(5..9), "x")]), "ab");
    }

    #[test]
    fn a_trigger_function_of_two_tables_leaves_new_unproven() {
        let object = ObjectText {
            kind: ObjectKind::ScalarFunction,
            schema: "public".into(),
            name: "touch".into(),
            text: "CREATE FUNCTION touch() RETURNS trigger AS $$ BEGIN NEW.email := ''; RETURN NEW; END $$ LANGUAGE plpgsql".into(),
            off: Vec::new(),
        };
        let table = |t: &str| ("public".to_string(), t.to_string());
        let mut tables = HashMap::new();
        tables.insert(table("touch"), BTreeSet::from([table("customers")]));
        let db = catalog(DatabaseType::Postgres);
        let one = find_in_object(&object, &target(Some("email"), "contact"), &db, &tables);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].certainty, Certainty::Proven);
        tables.insert(
            table("touch"),
            BTreeSet::from([table("customers"), table("orders")]),
        );
        let two = find_in_object(&object, &target(Some("email"), "contact"), &db, &tables);
        assert!(two.iter().all(|f| f.certainty != Certainty::Proven));
        assert_eq!(two.len(), 1);
    }

    #[test]
    fn the_default_schema_comes_from_the_connection_or_is_unknown() {
        use sqlly_core::warehouse::{RedshiftSettings, SnowflakeSettings};
        let mut profile = ConnectionProfile::azure_sql_entra_browser("p", "server", "app");
        profile.database_type = DatabaseType::Snowflake;
        assert_eq!(stated_schema(&profile, "app"), None);
        for (named, wanted) in [(None, None), (Some(" "), None), (Some("RAW"), Some("RAW"))] {
            profile.warehouse = Some(WarehouseSettings::Snowflake(SnowflakeSettings {
                schema: named.map(Into::into),
                ..SnowflakeSettings::default()
            }));
            assert_eq!(stated_schema(&profile, "app").as_deref(), wanted);
        }
        // The server is asked.
        profile.database_type = DatabaseType::Redshift;
        profile.warehouse = Some(WarehouseSettings::Redshift(RedshiftSettings::default()));
        assert_eq!(stated_schema(&profile, "app"), None);
        assert!(current_schema_sql(DatabaseType::Redshift).is_some());
        profile.database_type = DatabaseType::MySql;
        assert_eq!(stated_schema(&profile, "app").as_deref(), Some("app"));
        assert_eq!(stated_schema(&profile, ""), None);
    }

    #[tokio::test]
    async fn a_routine_with_several_versions_is_found() {
        use crate::tool_read::{ToolTable, test_support::Failing};
        let cell = |text: &str| sqlly_core::CellValue::String(text.into());
        let column = |name: &str| sqlly_core::ResultColumn {
            name: name.into(),
            data_type: "text".into(),
            nullable: true,
        };
        let answer = ToolTable {
            columns: vec![column("schema_name"), column("name")],
            rows: [("main", "f"), ("main", "g"), ("raw", "f"), ("main", "f")]
                .map(|(schema, name)| vec![cell(schema), cell(name)])
                .to_vec(),
            truncated: false,
        };
        let mut services = Services::new();
        services.queries = Failing::new(vec![answer], "no more");
        let mut profile = ConnectionProfile::azure_sql_entra_browser("p", "server", "app");
        profile.database_type = DatabaseType::DuckDb;
        let found = overloaded(&services, &profile, "app", &CancellationToken::new()).await;
        let wanted = HashSet::from([("main".to_string(), "f".to_string())]);
        assert_eq!(found, Ok(wanted));
        let safe = sqlly_intel::query::safety::classify_select_only_for;
        for (db, count) in [
            (DatabaseType::Snowflake, 2),
            (DatabaseType::DuckDb, 1),
            (DatabaseType::Redshift, 1),
            // Every version of a function is read here.
            (DatabaseType::Postgres, 0),
        ] {
            let queries = routine_versions(db, "app");
            assert_eq!(queries.len(), count);
            assert!(queries.iter().all(|sql| safe(db, sql).select_only));
        }
    }

    #[test]
    fn a_sql_server_object_is_read_from_its_own_schema() {
        let db = DatabaseType::SqlServer;
        let columns =
            ["dbo", "sales"].map(|s| (s.to_string(), "customers".to_string(), "email".to_string()));
        let catalog = Catalog::new(db, Some("dbo"), columns);
        let mut target = target(Some("email"), "contact");
        target.db = db;
        target.schema = "dbo".into();
        let found = |schema: &str| {
            let object = ObjectText {
                kind: ObjectKind::StoredProcedure,
                schema: schema.into(),
                name: "p".into(),
                text: "CREATE PROC p AS SELECT 1 FROM customers WHERE email = ''".into(),
                off: Vec::new(),
            };
            find_in_object(&object, &target, &catalog, &HashMap::new()).len()
        };
        assert_eq!(found("dbo"), 1);
        assert_eq!(found("sales"), 0);
    }

    #[test]
    fn a_snowflake_view_is_read_from_its_own_schema_and_a_procedure_from_none() {
        let db = DatabaseType::Snowflake;
        let columns = ["PUBLIC", "RAW"]
            .map(|s| (s.to_string(), "CUSTOMERS".to_string(), "EMAIL".to_string()));
        let catalog = Catalog::new(db, Some("PUBLIC"), columns);
        let mut target = target(Some("EMAIL"), "CONTACT");
        target.db = db;
        target.table = "CUSTOMERS".into();
        let mut found = |table: &str, kind: ObjectKind, text: &str| {
            target.schema = table.into();
            let object = ObjectText {
                kind,
                schema: "RAW".into(),
                name: "O".into(),
                text: text.into(),
                off: Vec::new(),
            };
            let found = find_in_object(&object, &target, &catalog, &HashMap::new());
            found.iter().map(|f| f.certainty).collect::<Vec<_>>()
        };
        let view = "CREATE VIEW RAW.O AS SELECT 1 AS N FROM CUSTOMERS WHERE EMAIL = ''";
        assert_eq!(found("PUBLIC", ObjectKind::View, view), []);
        assert_eq!(found("RAW", ObjectKind::View, view), [Certainty::Proven]);
        let procedure = "CREATE OR REPLACE PROCEDURE RAW.O() RETURNS TABLE () LANGUAGE SQL AS $$ BEGIN DELETE FROM CUSTOMERS WHERE EMAIL = ''; END $$";
        for table in ["PUBLIC", "RAW"] {
            let left = found(table, ObjectKind::StoredProcedure, procedure);
            assert_eq!(left.len(), 1, "{table}");
            assert_ne!(left[0], Certainty::Proven, "{table}");
        }
    }

    #[test]
    fn the_children_of_a_table_are_asked_for_by_quoted_name() {
        let sql = pg_children("s", "it's");
        assert!(sql.contains("c.relname = 'it''s'"));
        let safe = sqlly_intel::query::safety::classify_select_only_for;
        assert!(safe(DatabaseType::Postgres, &sql).select_only);
        assert!(safe(DatabaseType::SqlServer, TDS_SETTINGS_OFF).select_only);
    }

    /// Answers each query with the rows of the first route it contains.
    struct Routed(Vec<(&'static str, Vec<Vec<sqlly_core::CellValue>>)>);

    #[async_trait::async_trait]
    impl crate::query::QueryExecutor for Routed {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            sql: &str,
            _: usize,
        ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
            use crate::query::QueryEvent;
            let (tx, events) = tokio::sync::mpsc::channel(4);
            if let Some((_, rows)) = self.0.iter().find(|(part, _)| sql.contains(part)) {
                let rows = rows.clone();
                let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
            }
            let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
            Ok(crate::query::QueryHandle {
                task_id: "t".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_script_is_only_made_from_definitions_that_are_still_there() {
        let cell = |text: &str| sqlly_core::CellValue::String(text.into());
        let ask = async |columns: &[&str], definition: Option<&str>| {
            let columns = columns
                .iter()
                .map(|table| vec![cell("dbo"), cell(table), cell("id")])
                .collect();
            let mut routes = vec![("FROM sys.columns c JOIN sys.objects o", columns)];
            if let Some(text) = definition {
                routes.push((
                    "OBJECT_DEFINITION(OBJECT_ID(N'dbo.p'))",
                    vec![vec![cell(text)]],
                ));
            }
            let queries: std::sync::Arc<dyn crate::query::QueryExecutor> =
                std::sync::Arc::new(Routed(routes));
            let mut services = Services::new();
            services.metadata = std::sync::Arc::new(crate::metadata::DefaultMetadataService::new(
                queries.clone(),
            ));
            services.queries = queries;
            let mut target = target(None, "clients");
            target.db = DatabaseType::SqlServer;
            target.schema = "dbo".into();
            let object = ObjectText {
                kind: ObjectKind::StoredProcedure,
                schema: "dbo".into(),
                name: "p".into(),
                text: "CREATE PROC p AS SELECT 1".into(),
                off: Vec::new(),
            };
            let secret = sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "k".into(),
            };
            let profile = ConnectionProfile::sql_login("t", "localhost", "sa", secret);
            let cancel = CancellationToken::new();
            recheck(services, profile, target, None, vec![object], cancel).await
        };
        let same = Some("CREATE PROC p AS SELECT 1");
        assert_eq!(ask(&["customers"], same).await, Ok(Recheck::Same));
        let changed = Ok(Recheck::Changed(vec!["dbo.p".to_string()]));
        let newer = Some("CREATE PROC p AS SELECT 2");
        assert_eq!(ask(&["customers"], newer).await, changed);
        assert_eq!(ask(&["customers"], None).await, changed);
        assert_eq!(
            ask(&["customers", "clients"], same).await,
            Ok(Recheck::Blocked(Collision::Table))
        );
        assert_eq!(
            ask(&["orders"], same).await,
            Ok(Recheck::Blocked(Collision::Missing))
        );
    }
}
