//! Reading the database for a comparison, and opening the migration script.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use gpui::{AsyncApp, Context, Entity, WeakEntity};
use sqlly_core::{ConnectionProfile, StudioError};
use sqlly_diagram_introspection::ImportResult;
use sqlly_diagram_model::{Diagram, Dialect, EntityId, EntityKind};
use sqlly_services::Services;
use sqlly_services::alter::TableSnapshot;
use sqlly_services::metadata::{BulkColumnRow, ForeignKeyRow, MetadataNode, PrimaryKeyRow};

use super::super::{
    DiagramStudioHost, LiveSourceBinding, build_import_result_from_metadata,
    dialect_for_database_type,
};
use super::MigrationRequest;
use super::script::{ScriptInput, build, moved_since, tables_to_read};
use crate::app::{AppView, StatusLevel};
use crate::connection::ConnectionStore;
use crate::localization::{format, text};
use crate::workbench::kit::CancelOnDrop;
use crate::workbench::sign_in::{SignIn, can_expire};
use tokio_util::sync::CancellationToken;

/// What a diagram is made from.
pub(in crate::app) struct Catalog {
    pub(in crate::app) tables: Vec<MetadataNode>,
    pub(in crate::app) columns: Vec<BulkColumnRow>,
    pub(in crate::app) primary_keys: Vec<PrimaryKeyRow>,
    pub(in crate::app) foreign_keys: Vec<ForeignKeyRow>,
}

/// A list an engine has no notion of is empty; a list that could not be read
/// is an error, or a whole schema would look dropped.
fn listed<T>(result: Result<Vec<T>, StudioError>) -> Result<Vec<T>, String> {
    match result {
        Ok(rows) => Ok(rows),
        Err(
            StudioError::NotImplemented(_)
            | StudioError::CapabilityNotSupported(_)
            | StudioError::CapabilityNotSupportedMessage(_),
        ) => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}

/// Reads all of it or fails: a diagram made from half a catalog would later
/// show the other half as new in the database.
pub(in crate::app) async fn read_catalog(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
) -> Result<Catalog, String> {
    let metadata = &services.metadata;
    let tables = metadata
        .list_tables(profile, database, None)
        .await
        .map_err(|e| e.to_string())?;
    let columns = metadata
        .list_all_columns(profile, database)
        .await
        .map_err(|e| e.to_string())?;
    if columns.is_empty() && !tables.is_empty() {
        return Err(text("workbench.schema_design.status.no_columns_read"));
    }
    Ok(Catalog {
        primary_keys: listed(metadata.list_primary_keys(profile, database).await)?,
        foreign_keys: listed(metadata.list_foreign_keys(profile, database).await)?,
        tables,
        columns,
    })
}

/// A table the diagram or its last import has.
struct KnownTable {
    schema: String,
    name: String,
    has_columns: bool,
}

fn known_tables<'a>(diagrams: impl Iterator<Item = &'a Diagram>) -> Vec<KnownTable> {
    diagrams
        .flat_map(|diagram| {
            diagram
                .entities
                .values()
                .filter(|table| table.kind == EntityKind::Table)
                .map(move |table| KnownTable {
                    schema: diagram
                        .schemas
                        .get(&table.schema)
                        .map(|schema| schema.name.clone())
                        .unwrap_or_default(),
                    name: table.name.clone(),
                    has_columns: !table.column_data.is_empty(),
                })
        })
        .collect()
}

/// Limits a catalog to what the import was limited to, and to every table the
/// diagram knows: one that was renamed, drawn since, or has lost the foreign
/// key that brought it in is still in the database.
fn limit(
    catalog: &mut Catalog,
    binding: &LiveSourceBinding,
    dialect: Dialect,
    known: &[KnownTable],
) -> Result<(), String> {
    let policy = dialect.identifier_policy();
    let same = |a: &str, b: &str| policy.fold(a.trim()) == policy.fold(b.trim());
    // Flat engines list tables without a schema.
    let is = |table: &MetadataNode, schema: &str, name: &str| {
        same(&table.name, name)
            && table
                .schema
                .as_deref()
                .is_none_or(|s| s.trim().is_empty() || same(s, schema))
    };
    let with_columns: HashSet<(String, String)> = catalog
        .columns
        .iter()
        .map(|row| {
            (
                policy.fold(row.schema.trim()),
                policy.fold(row.object.trim()),
            )
        })
        .collect();
    // Without the right to see them, a server lists a table and leaves its
    // columns out; every one of them would look dropped.
    if let Some(table) = catalog.tables.iter().find(|table| {
        known
            .iter()
            .any(|k| k.has_columns && is(table, &k.schema, &k.name))
            && !with_columns.contains(&(
                policy.fold(table.schema.as_deref().unwrap_or_default().trim()),
                policy.fold(table.name.trim()),
            ))
    }) {
        return Err(format(
            "workbench.schema_design.status.columns_not_read",
            &[("table", &table.name)],
        ));
    }

    let schema_filter = binding
        .schema_filter
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    if binding.table_filter.is_none() && schema_filter.is_none() {
        return Ok(());
    }
    let foreign_keys = &catalog.foreign_keys;
    catalog.tables.retain(|table| {
        let imported = match (&binding.table_filter, schema_filter) {
            (Some((schema, name)), _) => {
                is(table, schema, name)
                    || foreign_keys.iter().any(|key| {
                        let from = (&key.from_schema, &key.from_table);
                        let to = (&key.to_schema, &key.to_table);
                        [(from, to), (to, from)].into_iter().any(|(one, other)| {
                            is(table, one.0, one.1)
                                && same(other.1, name)
                                && (schema.trim().is_empty() || same(other.0, schema))
                        })
                    })
            }
            (None, Some(schema)) => table.schema.as_deref().is_some_and(|s| same(s, schema)),
            (None, None) => true,
        };
        imported || known.iter().any(|k| is(table, &k.schema, &k.name))
    });
    Ok(())
}

async fn read_schema(
    services: Services,
    profile: ConnectionProfile,
    binding: LiveSourceBinding,
    known: Vec<KnownTable>,
) -> Result<ImportResult, String> {
    let database = &binding.database;
    // The connection's engine, not the diagram's: the diagram may be for
    // another one, and then the comparison says so.
    let dialect = dialect_for_database_type(profile.database_type);
    let mut catalog = read_catalog(&services, &profile, database).await?;
    limit(&mut catalog, &binding, dialect, &known)?;
    let connection_ref = binding
        .connection_ref
        .clone()
        .or_else(|| Some(profile.id.0.to_string()));
    Ok(build_import_result_from_metadata(
        database,
        dialect,
        connection_ref,
        None,
        None,
        &catalog.tables,
        &catalog.columns,
        &catalog.primary_keys,
        &catalog.foreign_keys,
    ))
}

/// The catalog entries of `wanted`. One that cannot be read fails them all:
/// half a script would look like a whole one.
async fn read_tables(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
    wanted: Vec<(EntityId, Option<String>, String)>,
) -> Result<BTreeMap<EntityId, TableSnapshot>, String> {
    let mut read = BTreeMap::new();
    for (id, schema, table) in wanted {
        let snapshot = sqlly_services::load_table_snapshot(
            &*services.queries,
            profile,
            database,
            schema.as_deref(),
            &table,
        )
        .await
        .map_err(|e| std::format!("{table}: {}", crate::localization::message(e.message())))?;
        read.insert(id, snapshot);
    }
    Ok(read)
}

/// What `read` finds on `profile`, whose sign-in works by then. `None` when
/// `stop` came first; nothing is sent after that.
async fn read_signed<T, F>(
    app: &WeakEntity<AppView>,
    profile: ConnectionProfile,
    stop: &CancellationToken,
    cx: &mut AsyncApp,
    read: impl FnOnce(ConnectionProfile) -> F,
) -> Option<Result<T, String>>
where
    T: Send + 'static,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    let profile = if can_expire(&profile) {
        let (request, answered) = SignIn::new(profile, true);
        app.update(cx, |app, cx| app.sign_in_for_page(&request, cx))
            .ok()?;
        let answer = tokio::select! {
            biased;
            _ = stop.cancelled() => return None,
            answer = answered => answer.ok()?,
        };
        match answer {
            Ok(signed) => *signed,
            Err(why) => return Some(Err(why)),
        }
    } else {
        profile
    };
    let (work, stopped) = (read(profile), stop.clone());
    let found = crate::tokio_handle()
        .spawn(async move {
            tokio::select! {
                biased;
                _ = stopped.cancelled() => None,
                found = work => Some(found),
            }
        })
        .await
        .unwrap_or_else(|e| Some(Err(e.to_string())));
    found.filter(|_| !stop.is_cancelled())
}

/// Reading for `host` from now on: ends what it read until now.
fn begin(host: &Entity<DiagramStudioHost>, cx: &mut Context<AppView>) -> CancellationToken {
    let stop = CancellationToken::new();
    let reading = CancelOnDrop::new(stop.clone());
    host.update(cx, |host, _| host.reading = Some(reading));
    stop
}

impl AppView {
    /// The saved connection a diagram came from.
    fn diagram_profile(&self, binding: &LiveSourceBinding) -> Option<ConnectionProfile> {
        binding
            .connection_ref
            .as_deref()
            .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
            .and_then(|id| ConnectionStore::global().get(id))
            .or_else(|| {
                self.active_profile.clone().filter(|p| {
                    binding
                        .connection_ref
                        .as_deref()
                        .is_none_or(|r| r == p.id.0.to_string())
                })
            })
    }

    /// Reads the diagram's database and shows how the two differ.
    pub(in crate::app) fn compare_diagram_with_database(
        &mut self,
        host: Entity<DiagramStudioHost>,
        binding: LiveSourceBinding,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.diagram_profile(&binding) else {
            self.set_status(
                StatusLevel::Warning,
                text("shell.diagram.refresh_connection_missing"),
            );
            cx.notify();
            return;
        };
        self.set_status(StatusLevel::Info, text("shell.diagram.refreshing"));
        cx.notify();
        let known = {
            let host = host.read(cx);
            let design = host.session.read(cx).optimistic();
            known_tables([Some(design), host.base.as_ref()].into_iter().flatten())
        };
        let services = self.services_for_profile(&profile);
        let stop = begin(&host, cx);
        // Weak: the read must not keep a closed diagram.
        let host = host.downgrade();
        cx.spawn(async move |this, cx| {
            let read = |profile| read_schema(services, profile, binding, known);
            let outcome = read_signed(&this, profile, &stop, cx, read).await;
            let _ = this.update(cx, |app, cx| {
                match outcome {
                    Some(Ok(fresh)) => {
                        app.set_status(
                            StatusLevel::Info,
                            text("workbench.schema_design.status.compared"),
                        );
                        let _ = host.update(cx, |host, cx| {
                            host.present_refresh_result(fresh, cx);
                        });
                    }
                    Some(Err(error)) => app.set_status(
                        StatusLevel::Error,
                        format("shell.diagram.refresh_failed", &[("error", &error)]),
                    ),
                    None => {
                        app.diagram_read_stopped(&host, &text("shell.diagram.refreshing"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Reads the catalog entries the script starts from, writes it and opens
    /// it in a query tab. Nothing runs from here.
    pub(in crate::app) fn open_diagram_migration(
        &mut self,
        host: Entity<DiagramStudioHost>,
        request: Arc<MigrationRequest>,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.diagram_profile(&request.binding) else {
            self.set_status(
                StatusLevel::Warning,
                text("shell.diagram.refresh_connection_missing"),
            );
            host.update(cx, |host, cx| host.migration_answered(&request, &[], cx));
            cx.notify();
            return;
        };
        let database = request.binding.database.clone();
        let wanted = tables_to_read(
            profile.database_type,
            &request.live,
            &request.comparison,
            &request.keep_design,
        );
        let reading = format(
            "workbench.schema_design.status.reading_tables",
            &[("count", &wanted.len())],
        );
        self.set_status(StatusLevel::Info, reading.clone());
        cx.notify();
        let services = self.services_for_profile(&profile);
        let target = profile.clone();
        let stop = begin(&host, cx);
        let host = host.downgrade();
        cx.spawn(async move |this, cx| {
            let hydrated = cx
                .background_executor()
                .spawn(async move { crate::sql_credentials::hydrate_profile(profile) })
                .await;
            let outcome = match hydrated {
                Ok(profile) => {
                    let read = |profile: ConnectionProfile| async move {
                        read_tables(&services, &profile, &database, wanted).await
                    };
                    read_signed(&this, profile, &stop, cx, read).await
                }
                Err(reason) => Some(Err(crate::localization::message(reason))),
            };
            let _ = this.update(cx, |app, cx| {
                let nothing = |host: &mut DiagramStudioHost, cx: &mut Context<_>| {
                    host.migration_answered(&request, &[], cx);
                };
                match outcome {
                    Some(Ok(snapshots)) => {
                        if let Some(host) = host.upgrade() {
                            app.show_migration(&host, &request, &target, &snapshots, cx);
                        }
                    }
                    Some(Err(error)) => {
                        app.set_status(
                            StatusLevel::Error,
                            format(
                                "workbench.schema_design.status.script_failed",
                                &[("error", &error)],
                            ),
                        );
                        let _ = host.update(cx, nothing);
                    }
                    None => {
                        app.diagram_read_stopped(&host, &reading, cx);
                        let _ = host.update(cx, nothing);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A diagram that was closed or replaced leaves no "reading" in the status
    /// line. One that has begun something else says so there itself.
    fn diagram_read_stopped(
        &mut self,
        host: &WeakEntity<DiagramStudioHost>,
        said: &str,
        cx: &Context<Self>,
    ) {
        let idle = host
            .upgrade()
            .is_none_or(|host| host.read(cx).reading.is_none());
        if idle && self.status_message == said {
            self.set_status(StatusLevel::Info, text("shell.status.ready"));
        }
    }

    fn show_migration(
        &mut self,
        host: &Entity<DiagramStudioHost>,
        request: &MigrationRequest,
        profile: &ConnectionProfile,
        snapshots: &BTreeMap<EntityId, TableSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if let Some(table) = moved_since(&request.live, snapshots) {
            host.update(cx, |host, cx| host.migration_answered(request, &[], cx));
            self.set_status(
                StatusLevel::Warning,
                format(
                    "workbench.schema_design.status.database_moved",
                    &[("table", &table)],
                ),
            );
            return;
        }
        let script = build(&ScriptInput {
            db: profile.database_type,
            database: &request.binding.database,
            design: &request.design,
            live: &request.live,
            comparison: &request.comparison,
            keep_design: &request.keep_design,
            snapshots,
            include_destructive: request.include_destructive,
        });
        host.update(cx, |host, cx| {
            host.migration_answered(request, &script.applied, cx);
        });
        if !script.has_steps && script.by_hand == 0 {
            self.set_status(
                StatusLevel::Info,
                text("workbench.schema_design.status.nothing_to_script"),
            );
            return;
        }
        self.new_tab(cx, Some(script.sql));
        // Pinned to the diagram's connection and idle until Run.
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.name = format(
                "workbench.schema_design.script.tab_title",
                &[("name", &request.design.name)],
            );
            tab.auto_named = false;
            tab.connection_target = Some(crate::tabs::TabConnectionTarget {
                profile_id: profile.id.0,
                database: Some(request.binding.database.clone()).filter(|d| !d.is_empty()),
            });
            tab.restored_connection_inert = true;
            let engine = profile.database_type;
            tab.editor
                .clone()
                .update(cx, |editor, cx| editor.set_database_type(engine, cx));
        }
        self.set_status(
            StatusLevel::Success,
            format(
                "workbench.schema_design.status.script_open",
                &[("lossy", &script.destructive), ("by_hand", &script.by_hand)],
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_list_the_engine_lacks_counts_as_empty() {
        assert_eq!(
            listed::<u8>(Err(StudioError::NotImplemented("list_foreign_keys"))),
            Ok(Vec::new())
        );
        assert_eq!(
            listed::<u8>(Err(StudioError::CapabilityNotSupported("no keys".into()))),
            Ok(Vec::new())
        );
        assert!(listed::<u8>(Err(StudioError::Connection("reset".into()))).is_err());
        assert!(listed::<u8>(Err(StudioError::QueryCancelled)).is_err());
    }

    fn catalog(tables: &[&str], keys: &[(&str, &str)]) -> Catalog {
        Catalog {
            tables: tables
                .iter()
                .map(|name| MetadataNode {
                    schema: Some("app".into()),
                    name: (*name).into(),
                    kind: sqlly_core::object_model::ObjectKind::Table,
                    detail: None,
                    partition_of: None,
                })
                .collect(),
            columns: tables
                .iter()
                .map(|name| BulkColumnRow {
                    schema: "app".into(),
                    object: (*name).into(),
                    column: "id".into(),
                    type_name: Some("integer".into()),
                    nullable: Some(false),
                    is_identity: false,
                })
                .collect(),
            primary_keys: Vec::new(),
            foreign_keys: keys
                .iter()
                .map(|(from, to)| ForeignKeyRow {
                    constraint_name: "fk".into(),
                    from_schema: "app".into(),
                    from_table: (*from).into(),
                    from_column: "id".into(),
                    to_schema: "app".into(),
                    to_table: (*to).into(),
                    to_column: "id".into(),
                })
                .collect(),
        }
    }

    fn known(name: &str) -> KnownTable {
        KnownTable {
            schema: "app".into(),
            name: name.into(),
            has_columns: true,
        }
    }

    fn focused_on(table: &str) -> LiveSourceBinding {
        LiveSourceBinding {
            connection_ref: None,
            database: "shop".into(),
            dialect: Dialect::Postgres,
            schema_filter: None,
            table_filter: Some(("app".into(), table.into())),
        }
    }

    /// Reads `sql` the way a comparison does and then the way a script does.
    async fn read_twice(sql: &str) -> Option<String> {
        let dir = tempfile::tempdir().expect("folder");
        let file = dir.path().join("shop.db");
        rusqlite::Connection::open(&file)
            .expect("open")
            .execute_batch(sql)
            .expect("tables");
        let mut profile = ConnectionProfile::sql_login(
            "shop",
            file.display().to_string(),
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = sqlly_core::DatabaseType::Sqlite;
        let services = Services::new();
        let binding = LiveSourceBinding {
            connection_ref: None,
            database: "main".into(),
            dialect: Dialect::Sqlite,
            schema_filter: None,
            table_filter: None,
        };
        let import = read_schema(services.clone(), profile.clone(), binding, Vec::new())
            .await
            .expect("schema");
        let id = sqlly_diagram_model::DiagramId::new(uuid::Uuid::from_u128(1));
        let live = sqlly_diagram_introspection::materialize_diagram(&import, id, "shop").diagram;
        assert!(!live.entities.is_empty());
        let wanted = live
            .entities
            .values()
            .map(|table| (table.id, None, table.name.clone()))
            .collect();
        let read = read_tables(&services, &profile, "main", wanted)
            .await
            .expect("tables");
        moved_since(&live, &read)
    }

    #[tokio::test]
    async fn an_untouched_sqlite_table_has_not_moved() {
        for table in [
            "id int NOT NULL PRIMARY KEY, name varchar(60) NOT NULL",
            "id INTEGER PRIMARY KEY, email varchar(80)",
            "id int PRIMARY KEY, total decimal(12,4)",
            "id int NOT NULL PRIMARY KEY, joined timestamp(6)",
            "id text, day date, at datetime, open boolean, rate real",
            "a int, b int, PRIMARY KEY (b, a)",
            "a, b text DEFAULT 'x'",
        ] {
            assert_eq!(
                read_twice(&std::format!("CREATE TABLE t ({table})")).await,
                None,
                "{table}"
            );
        }
    }

    #[test]
    fn a_limited_diagram_still_finds_every_table_it_knows() {
        // `users` was imported with its neighbours. Since then it was renamed
        // to `people`, and `tags` was drawn and created.
        let mut read = catalog(
            &["people", "orders", "tags", "audit"],
            &[("orders", "people")],
        );
        let names = [known("people"), known("orders"), known("tags")];
        limit(&mut read, &focused_on("users"), Dialect::Postgres, &names).expect("limited");
        let left: Vec<&str> = read.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(left, ["people", "orders", "tags"]);

        let mut read = catalog(&["users", "orders", "audit"], &[("orders", "users")]);
        limit(&mut read, &focused_on("users"), Dialect::Postgres, &[]).expect("limited");
        let left: Vec<&str> = read.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(left, ["users", "orders"]);
    }

    #[test]
    fn a_known_table_without_columns_stops_the_comparison() {
        let mut read = catalog(&["users", "orders"], &[]);
        read.columns.retain(|c| c.object != "orders");
        let mut whole = focused_on("users");
        whole.table_filter = None;
        assert!(limit(&mut read, &whole, Dialect::Postgres, &[known("users")]).is_ok());
        assert!(limit(&mut read, &whole, Dialect::Postgres, &[known("orders")]).is_err());
    }
}
