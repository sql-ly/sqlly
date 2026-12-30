//! Streaming database dump writer (native targets only).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use chrono::Utc;
use sqlly_core::{CellValue, ObjectKind, StudioError, StudioResult};
use sqlly_intel::intellisense::{ClickedRole, NavigationTarget, RoutineKind};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

use crate::ddl::{DdlOptions, fetch_ddl_document_with};
use crate::dump_catalog::{
    ATTACHED_SQLITE_SQL, PG_DEPENDENCIES_SQL, PG_EXTENSIONS_SQL, PG_USER_TYPES_SQL, PgDependencies,
    PgExtension, PgPrelude, PgPreludeParts, PgSequence, PgUserType, attached_sqlite,
    dependency_order, dump_schemas, engine_owned_labels, engine_owned_objects_sql, is_sqlite,
    parse_pg_dependencies, parse_pg_extensions, parse_pg_sequences, parse_pg_user_types,
    pg_sequences_sql, pg_structure_prelude, pg_zero_column_insert, pg_zero_column_rows_sql,
};
use crate::dump_render::{
    DatabaseDefaults, DumpContent, DumpLayout, DumpOptions, batch_end, drop_statement, dump_header,
    guard_batches, identity_guard, insert_batch_prefix, order_tables,
    render_insert_batch_with_prefix_into, script_closing, script_definition, script_opening,
    table_key,
};

/// `BufWriter` capacity for dump output files (128 KiB).
const DUMP_BUF_CAPACITY: usize = 128 * 1024;
use crate::metadata::{BulkColumnRow, profile_with_db};
use crate::query::{QueryEvent, STOPPED_EARLY};
use crate::safe_output::{self, CommitError, StagedFile, StagedFolder};
use crate::script_set::comment_safe;
use crate::services::Services;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpPhase {
    Enumerating,
    Structure,
    Data,
    Finishing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpProgress {
    pub phase: DumpPhase,
    pub object: String,
    pub objects_done: usize,
    pub objects_total: usize,
    pub rows_written: u64,
    pub bytes_written: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpReport {
    /// Every file written; none when the dump was cancelled.
    pub files: Vec<PathBuf>,
    /// The file, or the folder of a dump with one file per object. The chosen
    /// one only when the dump [is complete](Self::is_complete): what exists of
    /// an incomplete one is kept under another name.
    pub saved_to: Option<PathBuf>,
    pub rows_written: u64,
    pub bytes_written: u64,
    pub warnings: Vec<sqlly_core::DisplayMessage>,
    /// Tables whose rows could not be read, or not to the end.
    pub incomplete: Vec<String>,
    /// Objects whose definition could not be read, also when a table is
    /// written without what only that says.
    pub missing_definitions: Vec<String>,
    pub elapsed_ms: u128,
    pub cancelled: bool,
}

impl DumpReport {
    /// Everything asked for is in the output. Anything else is not a success,
    /// and no older copy may be deleted for it.
    pub fn is_complete(&self) -> bool {
        !self.cancelled && self.incomplete.is_empty() && self.missing_definitions.is_empty()
    }

    /// The objects without all their rows or without their definition.
    pub fn gaps(&self) -> Vec<&str> {
        let mut gaps: Vec<&str> = Vec::new();
        for name in self.missing_definitions.iter().chain(&self.incomplete) {
            if !gaps.contains(&name.as_str()) {
                gaps.push(name);
            }
        }
        gaps
    }
}

#[derive(Clone)]
struct DumpObject {
    schema: String,
    name: String,
    kind: ObjectKind,
    label: String,
}

#[derive(Clone)]
struct TableDumpInfo {
    schema: String,
    name: String,
    label: String,
    columns: Vec<String>,
    identity_columns: Vec<String>,
}

enum Target {
    File(StagedFile),
    Folder(StagedFolder),
}

struct DumpWriter {
    db: DatabaseType,
    /// A wrapped SQL Server dump: every `GO` is followed by the batch guard.
    guarded: bool,
    /// The files of a folder, relative to it, in the order they run.
    parts: Vec<PathBuf>,
    /// Before `target`: an open file cannot be deleted on Windows.
    writer: Option<BufWriter<File>>,
    target: Target,
    bytes_written: u64,
    sequence: usize,
}

/// What a finished dump left behind.
struct Written {
    files: Vec<PathBuf>,
    /// The file or folder.
    saved_to: PathBuf,
}

impl DumpWriter {
    fn new(db: DatabaseType, layout: DumpLayout, output: &Path) -> StudioResult<Self> {
        let target = match layout {
            DumpLayout::SingleFile => Target::File(StagedFile::create(output)?),
            DumpLayout::FilePerObject => {
                let folder = StagedFolder::create(output)?;
                for part in PART_FOLDERS {
                    fs::create_dir(folder.path().join(part))?;
                }
                Target::Folder(folder)
            }
        };
        Ok(Self {
            db,
            guarded: false,
            parts: Vec::new(),
            writer: None,
            target,
            bytes_written: 0,
            sequence: 0,
        })
    }

    /// Start the next file of a folder; a single file just goes on.
    fn open_part(&mut self, subdir: &str, name: &str) -> StudioResult<()> {
        if matches!(self.target, Target::File(_)) {
            return Ok(());
        }
        self.sequence += 1;
        let file_name = format!("{:03}_{}.sql", self.sequence, sanitize_filename(name));
        self.open_file(Path::new(subdir).join(file_name))
    }

    fn open_file(&mut self, part: PathBuf) -> StudioResult<()> {
        self.close_current()?;
        let file = match &self.target {
            Target::File(file) => file.open()?,
            Target::Folder(folder) => File::create(folder.path().join(&part))?,
        };
        self.parts.push(part);
        self.writer = Some(BufWriter::with_capacity(DUMP_BUF_CAPACITY, file));
        Ok(())
    }

    fn write_str(&mut self, text: &str) -> StudioResult<()> {
        if let Some(writer) = self.writer.as_mut() {
            writer.write_all(text.as_bytes())?;
            self.bytes_written += text.len() as u64;
        }
        Ok(())
    }

    /// Returns the file, written but not synced, unless it is one of a folder.
    fn close_current(&mut self) -> StudioResult<Option<File>> {
        let Some(writer) = self.writer.take() else {
            return Ok(None);
        };
        let file = writer
            .into_inner()
            .map_err(std::io::IntoInnerError::into_error)?;
        if matches!(self.target, Target::Folder(_)) {
            safe_output::sync(&file)?;
            return Ok(None);
        }
        Ok(Some(file))
    }

    /// Write the header comments and `opening` (see [`script_opening`]).
    fn write_header(&mut self, header: &str, opening: &str) -> StudioResult<()> {
        self.open_file(PathBuf::from("00_header.sql"))?;
        self.write_str(header)?;
        self.write_str(opening)
    }

    /// Stop here. A file or folder is as it was before; whoever reads a pipe
    /// is told.
    fn cancel(mut self) -> StudioResult<()> {
        if matches!(&self.target, Target::File(file) if file.is_direct()) {
            self.write_str("-- CANCELLED\n")?;
            self.close_current()?;
        }
        Ok(())
    }

    /// Write `epilogue` (see [`script_closing`]) and give the output its
    /// name: the chosen one only when it is `complete`.
    fn finish(mut self, epilogue: &str, complete: bool) -> StudioResult<Written> {
        if matches!(self.target, Target::Folder(_)) {
            self.open_file(PathBuf::from("99_epilogue.sql"))?;
        }
        self.write_str(epilogue)?;
        let written = self.close_current()?;
        match self.target {
            Target::File(staged) => {
                let saved_to = match written {
                    Some(file) if complete => staged.commit_written(file)?,
                    None if complete => staged.commit()?,
                    written => {
                        drop(written);
                        staged.keep_incomplete()
                    }
                };
                Ok(Written {
                    files: vec![saved_to.clone()],
                    saved_to,
                })
            }
            Target::Folder(folder) => {
                let saved_to = if complete {
                    let output = folder.target().to_path_buf();
                    write_manifest(&folder.path(), &output, &self.parts)?;
                    match folder.install() {
                        Ok(()) => output,
                        Err(error) => {
                            if let CommitError::NotReplaced { kept, .. } = &error {
                                let _ = write_manifest(kept, kept, &self.parts);
                            }
                            return Err(error.into());
                        }
                    }
                } else {
                    let kept = folder.keep_incomplete();
                    let _ = write_manifest(&kept, &kept, &self.parts);
                    kept
                };
                for part in PART_FOLDERS {
                    fs::create_dir_all(saved_to.join(part))?;
                }
                let mut files: Vec<PathBuf> =
                    self.parts.iter().map(|part| saved_to.join(part)).collect();
                files.push(saved_to.join(MANIFEST));
                Ok(Written { files, saved_to })
            }
        }
    }
}

const PART_FOLDERS: [&str; 2] = ["structure", "data"];
const MANIFEST: &str = "manifest.sql";

/// Lists the files as they are found once they are in `home`.
fn write_manifest(folder: &Path, home: &Path, parts: &[PathBuf]) -> StudioResult<()> {
    let mut out = File::create(folder.join(MANIFEST))?;
    for part in parts {
        writeln!(out, ":r {}", home.join(part).display())?;
    }
    safe_output::sync(&out)?;
    Ok(())
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Reorder `objects` to follow `order` (qualified labels): named objects
/// first, in the list's order; the rest after, keeping their current order.
/// A stable sort, so objects sharing a label (overloaded routines) keep
/// their relative order.
fn apply_structure_order(objects: &mut [DumpObject], order: &[String]) {
    let mut rank: HashMap<&str, usize> = HashMap::with_capacity(order.len());
    for (i, label) in order.iter().enumerate() {
        rank.entry(label.as_str()).or_insert(i);
    }
    objects.sort_by_key(|obj| rank.get(obj.label.as_str()).copied().unwrap_or(usize::MAX));
}

fn navigation_target(obj: &DumpObject) -> NavigationTarget {
    match obj.kind {
        ObjectKind::View => NavigationTarget::Table {
            catalog: None,
            schema: obj.schema.clone(),
            name: obj.name.clone(),
            clicked: ClickedRole::View,
        },
        ObjectKind::StoredProcedure => NavigationTarget::Routine {
            catalog: None,
            schema: obj.schema.clone(),
            name: obj.name.clone(),
            kind: RoutineKind::Procedure,
            clicked: ClickedRole::Procedure,
        },
        ObjectKind::ScalarFunction | ObjectKind::TableFunction | ObjectKind::AggregateFunction => {
            NavigationTarget::Routine {
                catalog: None,
                schema: obj.schema.clone(),
                name: obj.name.clone(),
                kind: RoutineKind::Function,
                clicked: ClickedRole::Function,
            }
        }
        _ => NavigationTarget::Table {
            catalog: None,
            schema: obj.schema.clone(),
            name: obj.name.clone(),
            clicked: ClickedRole::Table,
        },
    }
}

fn select_star_sql(db: DatabaseType, schema: &str, table: &str) -> String {
    let q = match schema.is_empty() {
        true => db.quote_identifier(table),
        false => format!(
            "{}.{}",
            db.quote_identifier(schema),
            db.quote_identifier(table)
        ),
    };
    format!("SELECT * FROM {q}")
}

fn cyclic_tables_from_warnings(warnings: &[sqlly_core::DisplayMessage]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for warning in warnings {
        if !warning.contains("cycle") {
            continue;
        }
        for token in warning.split(|c: char| !c.is_alphanumeric() && c != '.' && c != '_') {
            if token.contains('.') {
                out.insert(token.to_string());
            }
        }
    }
    out
}

fn ncheck_sql(db: DatabaseType, schema: &str, table: &str, check: bool) -> Option<String> {
    if db.connection_kind() != ConnectionKind::Tds {
        return None;
    }
    let q = match schema.is_empty() {
        true => db.quote_identifier(table),
        false => format!(
            "{}.{}",
            db.quote_identifier(schema),
            db.quote_identifier(table)
        ),
    };
    Some(if check {
        format!("ALTER TABLE {q} WITH CHECK CHECK CONSTRAINT ALL;")
    } else {
        format!("ALTER TABLE {q} NOCHECK CONSTRAINT ALL;")
    })
}

pub async fn run_database_dump(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    output: &Path,
    opts: &DumpOptions,
    cancel: Arc<AtomicBool>,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
) -> StudioResult<DumpReport> {
    let started = Instant::now();
    let db = profile.database_type;
    let batch_size = opts.effective_batch_size(db);
    let mut warnings = Vec::new();
    let mut rows_written = 0u64;
    let mut incomplete: Vec<String> = Vec::new();

    progress(DumpProgress {
        phase: DumpPhase::Enumerating,
        object: String::new(),
        objects_done: 0,
        objects_total: 0,
        rows_written: 0,
        bytes_written: 0,
    });

    let duckdb_name;
    let database = if db.connection_kind() == ConnectionKind::DuckDbFile {
        duckdb_name = duckdb_database(services, profile, database).await?;
        duckdb_name.as_str()
    } else {
        database
    };
    let attached = if is_sqlite(db) {
        let rows = crate::ddl::collect_rows(
            services.queries.as_ref(),
            profile_with_db(profile, database),
            ATTACHED_SQLITE_SQL,
        )
        .await?;
        rows.into_iter()
            .filter_map(|row| match row.into_iter().next() {
                Some(CellValue::String(name)) => Some(name),
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    if let Some(attached) = attached_sqlite(database, &attached, opts.schemas.as_deref()) {
        return Err(StudioError::InvalidInputMessage(
            sqlly_core::DisplayMessage::new(
                "services.dump.attached_database",
                format!(
                    "“{attached}” is attached to this SQLite connection. Connect to its own file to export it."
                ),
            )
            .with_arg("database", attached),
        ));
    }

    // The catalog's schema list includes the engine's own schemas (the
    // explorer shows them in its System Schemas folder); a dump leaves them
    // out unless the caller asked for one by name.
    let listed = services.metadata.list_schemas(profile, database).await?;
    let schemas = dump_schemas(db, database, listed, opts.schemas.as_deref());

    let mut tables = Vec::new();
    let mut views = Vec::new();
    let mut routines = Vec::new();

    for schema in &schemas {
        for node in services
            .metadata
            .list_tables(profile, database, Some(schema))
            .await?
        {
            let schema_name = node.schema.clone().unwrap_or_else(|| schema.clone());
            tables.push(DumpObject {
                schema: schema_name.clone(),
                name: node.name.clone(),
                kind: ObjectKind::Table,
                label: table_key(&schema_name, &node.name),
            });
        }
        if opts.include_views {
            for node in services
                .metadata
                .list_views(profile, database, Some(schema))
                .await?
            {
                let schema_name = node.schema.clone().unwrap_or_else(|| schema.clone());
                views.push(DumpObject {
                    schema: schema_name.clone(),
                    name: node.name.clone(),
                    kind: ObjectKind::View,
                    label: table_key(&schema_name, &node.name),
                });
            }
        }
        if opts.include_routines {
            for node in services
                .metadata
                .list_programmable_objects(profile, database, Some(schema))
                .await?
            {
                let schema_name = node.schema.clone().unwrap_or_else(|| schema.clone());
                routines.push(DumpObject {
                    schema: schema_name.clone(),
                    name: node.name.clone(),
                    kind: node.kind,
                    label: table_key(&schema_name, &node.name),
                });
            }
        }
    }

    // An explicit object scope (e.g. a Deploy Cart group) filters the
    // enumerated objects by qualified label before anything is ordered or read.
    if let Some(objects) = &opts.objects {
        let scope: HashSet<&str> = objects.iter().map(String::as_str).collect();
        let in_scope = |obj: &DumpObject| scope.contains(obj.label.as_str());
        tables.retain(in_scope);
        views.retain(in_scope);
        routines.retain(in_scope);
    }

    // Objects an extension or the engine itself put in a user schema
    // (PostGIS's `spatial_ref_sys`, SQL Server's ms-shipped objects) come
    // back with the extension, not from the dump.
    let engine_owned = load_engine_owned(services, profile, database, &mut warnings).await;
    if !engine_owned.is_empty() {
        let user_object = |obj: &DumpObject| !engine_owned.contains(&obj.label);
        tables.retain(user_object);
        views.retain(user_object);
        routines.retain(user_object);
    }

    let fks = match services.metadata.list_foreign_keys(profile, database).await {
        Ok(fks) => fks,
        Err(StudioError::NotImplemented(_)) => {
            warnings.push(sqlly_core::DisplayMessage::new(
                "services.dump.warnings.foreign_keys_unavailable",
                "Foreign keys unavailable — table data order may not respect dependencies",
            ));
            Vec::new()
        }
        Err(err) => return Err(err),
    };

    let table_pairs: Vec<(String, String)> = tables
        .iter()
        .map(|t| (t.schema.clone(), t.name.clone()))
        .collect();
    let table_order = order_tables(&table_pairs, &fks);
    warnings.extend(table_order.warnings.clone());

    let columns = load_columns(services, profile, database, &tables, &mut warnings).await?;
    let duckdb_sequences =
        if opts.include_sequences && db.connection_kind() == ConnectionKind::DuckDbFile {
            load_duckdb_sequences(services, profile, database, &mut warnings).await
        } else {
            HashMap::new()
        };
    let mut table_by_label: HashMap<&str, &DumpObject> = HashMap::with_capacity(tables.len());
    for t in &tables {
        table_by_label.entry(t.label.as_str()).or_insert(t);
    }
    let mut table_infos: Vec<TableDumpInfo> = Vec::with_capacity(table_order.order.len());
    for key in &table_order.order {
        let Some(&obj) = table_by_label.get(key.as_str()) else {
            continue;
        };
        let cols = columns.get(key).cloned().unwrap_or_default();
        let col_names = cols.iter().map(|c| c.column.clone()).collect();
        let identity_columns = cols
            .iter()
            .filter(|c| c.is_identity)
            .map(|c| c.column.clone())
            .collect();
        table_infos.push(TableDumpInfo {
            schema: obj.schema.clone(),
            name: obj.name.clone(),
            label: obj.label.clone(),
            columns: col_names,
            identity_columns,
        });
    }

    let trigger_order = if db.connection_kind() == ConnectionKind::MySqlWire
        && routines.iter().any(|r| r.kind == ObjectKind::Trigger)
    {
        load_mysql_trigger_order(services, profile, database, &mut warnings).await
    } else {
        HashMap::new()
    };
    let writes_structure = matches!(
        opts.content,
        DumpContent::StructureOnly | DumpContent::StructureAndData
    );
    let writes_data = matches!(
        opts.content,
        DumpContent::DataOnly | DumpContent::StructureAndData
    );
    // PostgreSQL (CockroachDB has none of these catalogs): what views and
    // routines depend on, and the sequences, read once for the whole dump.
    // `None` means the catalog could not be read, and the dump falls back
    // to its plain order.
    let pg =
        db.connection_kind() == ConnectionKind::PostgresWire && db != DatabaseType::CockroachDb;
    let pg_deps = if pg && (!views.is_empty() || !routines.is_empty()) {
        load_pg_dependencies(services, profile, database, &mut warnings).await
    } else if pg {
        Some(PgDependencies::default())
    } else {
        None
    };
    let pg_sequences = if pg && (writes_structure || (writes_data && opts.include_sequences)) {
        load_pg_sequences(services, profile, database, &mut warnings).await
    } else {
        None
    };
    let structure_objects = {
        let mut ordered = Vec::new();
        views.sort_by(|a, b| a.label.cmp(&b.label));
        routines.sort_by(|a, b| a.label.cmp(&b.label));
        sort_triggers_by_firing_order(&mut routines, &trigger_order);
        let mut ordered_tables = Vec::with_capacity(table_order.order.len());
        for key in &table_order.order {
            if let Some(&obj) = table_by_label.get(key.as_str()) {
                ordered_tables.push(obj.clone());
            }
        }
        match &pg_deps {
            Some(deps) => ordered.extend(pg_creation_order(
                ordered_tables,
                views.clone(),
                routines.clone(),
                deps,
            )),
            None => {
                ordered.extend(ordered_tables);
                ordered.extend(views.clone());
                ordered.extend(routines.clone());
            }
        }
        if let Some(order) = &opts.structure_order {
            apply_structure_order(&mut ordered, order);
        }
        ordered
    };

    // `data_objects` narrows which in-scope tables write INSERT batches;
    // structure above still covers the whole `objects` scope.
    let data_tables: Vec<TableDumpInfo> = match &opts.data_objects {
        Some(list) => {
            let data_scope: HashSet<&str> = list.iter().map(String::as_str).collect();
            table_infos
                .into_iter()
                .filter(|t| data_scope.contains(t.label.as_str()))
                .collect()
        }
        None => table_infos,
    };
    let objects_total = match opts.content {
        DumpContent::StructureOnly => structure_objects.len(),
        DumpContent::DataOnly => data_tables.len(),
        DumpContent::StructureAndData => structure_objects.len() + data_tables.len(),
    };

    let defaults = if opts.creates_database(db) {
        load_database_defaults(services, profile, database, &mut warnings).await
    } else {
        DatabaseDefaults::default()
    };
    let mysql = db.connection_kind() == ConnectionKind::MySqlWire;
    let mysql_rules = if mysql && writes_structure {
        Some(
            crate::dump_mysql::load_server_rules(
                services.queries.as_ref(),
                &profile_with_db(profile, database),
            )
            .await,
        )
    } else {
        None
    };
    let guarded = opts.wraps_in_transaction(db);
    let mut header = dump_header(db, database, Utc::now(), opts);
    if mysql && writes_data {
        let versioned = crate::dump_mysql::versioned_tables(
            services.queries.as_ref(),
            &profile_with_db(profile, database),
        )
        .await;
        let notes: Vec<_> = match versioned {
            Ok(versioned) => data_tables
                .iter()
                .filter(|t| versioned.contains(&t.name))
                .map(|t| crate::dump_mysql::row_history_warning(&t.label))
                .collect(),
            Err(error) => {
                // The error can name a user and a host: not for the file.
                let note = crate::dump_mysql::ROW_HISTORY_UNREAD;
                header.push_str(&format!("-- {note}\n"));
                warnings.push(crate::dump_mysql::row_history_unread_warning(&error));
                Vec::new()
            }
        };
        for warning in notes {
            let line = comment_safe(warning.fallback());
            header.push_str(&format!("-- {line}\n"));
            warnings.push(warning);
        }
    }
    let opening = script_opening(db, database, opts, &defaults);

    // Every definition is read before anything is written, so a DROP is
    // only ever written for an object whose CREATE follows (a definition
    // that cannot be read must not cost the target its copy), and on
    // PostgreSQL all the DROPs can go first, in reverse dependency order.
    let mut fetched: Vec<(DumpObject, Definition)> = Vec::new();
    // Written, but without what only the stored definition says.
    let mut rebuilt: Vec<String> = Vec::new();
    if writes_structure {
        for (index, obj) in structure_objects.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(cancelled_report(
                    rows_written,
                    warnings,
                    incomplete,
                    started,
                ));
            }
            progress(DumpProgress {
                phase: DumpPhase::Structure,
                object: obj.label.clone(),
                objects_done: index,
                objects_total,
                rows_written,
                bytes_written: 0,
            });
            if let Some(rules) = &mysql_rules
                && obj.kind != ObjectKind::Table
            {
                let definition = match crate::dump_mysql::load_definition(
                    services.queries.as_ref(),
                    &profile_with_db(profile, database),
                    &obj.kind,
                    &obj.name,
                    rules,
                )
                .await
                {
                    Ok(Some(found)) => {
                        if found.names_database(database, rules) {
                            warnings.push(crate::dump_mysql::names_source_warning(
                                &obj.label, database,
                            ));
                        }
                        if found.has_plain_backslash() {
                            warnings.push(crate::dump_mysql::backslash_warning(&obj.label));
                        }
                        Definition::Defined(found.script(db, &obj.kind))
                    }
                    failed => {
                        let detail = failed.err().unwrap_or_else(|| {
                            "the server did not show its definition; reading it needs more privileges"
                                .to_string()
                        });
                        warnings.push(definition_unavailable(&obj.label, &detail));
                        Definition::Skipped(detail)
                    }
                };
                fetched.push((obj.clone(), definition));
                continue;
            }
            let doc = fetch_ddl_document_with(
                services.queries.as_ref(),
                profile,
                database,
                &navigation_target(obj),
                DdlOptions {
                    include_privileges: opts.include_privileges,
                    without_database: true,
                },
            )
            .await?;
            if doc.rebuilt {
                warnings.push(definition_unavailable(&obj.label, REBUILT));
                rebuilt.push(obj.label.clone());
            }
            let definition = if let Some(err) = doc.error {
                warnings.push(definition_unavailable(&obj.label, &err));
                Definition::Skipped(err)
            } else if let Some(source) = doc.primary_source() {
                Definition::Defined(guard_batches(
                    db,
                    &script_definition(db, &obj.kind, &source.body),
                    guarded,
                ))
            } else {
                let detail = "the server returned no definition".to_string();
                warnings.push(definition_unavailable(&obj.label, &detail));
                Definition::Skipped(detail)
            };
            fetched.push((obj.clone(), definition));
        }
    }
    if mysql && writes_structure {
        if opts.structure_order.is_none() {
            let objects: Vec<_> = fetched
                .iter()
                .map(|(obj, definition)| {
                    let text = match definition {
                        Definition::Defined(text) => Some(text.as_str()),
                        _ => None,
                    };
                    (obj.kind.clone(), obj.name.as_str(), text)
                })
                .collect();
            let order = crate::dump_mysql::creation_order(&objects, database);
            let mut slots: Vec<_> = fetched.into_iter().map(Some).collect();
            fetched = order.into_iter().filter_map(|i| slots[i].take()).collect();
        }
        if opts.objects.is_none() && opts.include_routines {
            warnings.extend(
                crate::dump_mysql::events_warning(
                    services.queries.as_ref(),
                    &profile_with_db(profile, database),
                )
                .await,
            );
        }
    }
    // Restoring rows must not fire the triggers: what they did is in the
    // rows already.
    let (fetched, after_data): (Vec<_>, Vec<_>) = fetched
        .into_iter()
        .partition(|(obj, _)| !(mysql && writes_data && obj.kind == ObjectKind::Trigger));

    let no_deps = PgDependencies::default();
    let deps = pg_deps.as_ref().unwrap_or(&no_deps);
    let schema_set: HashSet<&str> = schemas.iter().map(String::as_str).collect();
    // The sequences the dump creates itself; a serial's and an identity
    // column's come with their table.
    let explicit_sequences: Vec<PgSequence> = match (&pg_sequences, &opts.objects) {
        (Some(seqs), None) if writes_structure => seqs
            .iter()
            .filter(|s| s.is_explicit() && schema_set.contains(s.schema.as_str()))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let prelude = if writes_structure && db.connection_kind() == ConnectionKind::PostgresWire {
        let types = if opts.objects.is_none() {
            load_pg_user_types(services, profile, database, &schemas, &mut warnings).await
        } else {
            Vec::new()
        };
        let extensions = if pg && opts.objects.is_none() {
            load_pg_extensions(services, profile, database, &mut warnings).await
        } else {
            Vec::new()
        };
        let created_schemas: Vec<String> = match &opts.objects {
            None => schemas.clone(),
            Some(_) => {
                let mut seen: HashSet<&str> = HashSet::new();
                let mut used: Vec<String> = Vec::new();
                for obj in &structure_objects {
                    if seen.insert(obj.schema.as_str()) {
                        used.push(obj.schema.clone());
                    }
                }
                used
            }
        };
        let object_drops = if opts.drop_if_exists {
            pg_object_drops(db, &fetched, deps)
        } else {
            Vec::new()
        };
        let routines_created = fetched.iter().any(|(obj, def)| {
            matches!(def, Definition::Defined(_))
                && obj.kind != ObjectKind::Table
                && obj.kind != ObjectKind::View
                && obj.kind != ObjectKind::Trigger
        });
        pg_structure_prelude(
            db,
            PgPreludeParts {
                schemas: &created_schemas,
                extensions: &extensions,
                types: &types,
                sequences: &explicit_sequences,
                object_drops: &object_drops,
                drop: opts.drop_if_exists,
                routines: routines_created,
            },
        )
    } else {
        PgPrelude::default()
    };

    let mut writer = DumpWriter::new(db, opts.layout, output)?;
    if let Target::Folder(folder) = &writer.target {
        warnings.extend(folder.interrupted().iter().map(|path| {
            let path = path.display().to_string();
            sqlly_core::DisplayMessage::new(
                "services.dump.warnings.interrupted_export",
                format!(
                    "An earlier export to this folder was interrupted while it replaced files. The earlier files it had taken out are in {path}"
                ),
            )
            .with_arg("path", path)
        }));
    }
    writer.guarded = guarded;
    writer.write_header(&header, &format!("{opening}{}", prelude.sql))?;

    let cyclic = cyclic_tables_from_warnings(&warnings);
    let drops_up_front = db.connection_kind() == ConnectionKind::PostgresWire;

    for (obj, definition) in &fetched {
        write_object(
            &mut writer,
            db,
            opts,
            obj,
            definition,
            drops_up_front,
            &explicit_sequences,
        )?;
    }

    if matches!(
        opts.content,
        DumpContent::DataOnly | DumpContent::StructureAndData
    ) {
        for (index, table) in data_tables.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                writer.cancel()?;
                return Ok(cancelled_report(
                    rows_written,
                    warnings,
                    incomplete,
                    started,
                ));
            }

            progress(DumpProgress {
                phase: DumpPhase::Data,
                object: table.label.clone(),
                objects_done: structure_objects.len() + index,
                objects_total,
                rows_written,
                bytes_written: writer.bytes_written,
            });

            writer.open_part("data", &table.label)?;

            // A PostgreSQL table really can have no columns, and still rows.
            if table.columns.is_empty()
                && db.connection_kind() == ConnectionKind::PostgresWire
                && let Some(rows) =
                    pg_zero_column_row_count(services, profile, database, table).await
            {
                writer.write_str(&pg_zero_column_insert(db, &table.schema, &table.name, rows))?;
                rows_written += rows;
                write_separator_to_writer(&mut writer)?;
                continue;
            }

            // No column list means no INSERT this engine would accept (the
            // catalog returned no columns for the table): say so instead of
            // writing `INSERT INTO t () VALUES …`.
            if table.columns.is_empty() {
                warnings.push(
                    sqlly_core::DisplayMessage::new(
                        "services.dump.warnings.no_columns",
                        format!(
                            "{}: no columns were found, so its rows are not exported",
                            table.label
                        ),
                    )
                    .with_arg("table_name", table.label.clone()),
                );
                writer.write_str(&format!(
                    "-- SKIPPED: {} data (no columns were found)\n",
                    table.label
                ))?;
                incomplete.push(table.label.clone());
                write_separator_to_writer(&mut writer)?;
                continue;
            }

            if cyclic.contains(&table.label) {
                if let Some(sql) = ncheck_sql(db, &table.schema, &table.name, false) {
                    writer.write_str(&sql)?;
                    writer.write_str("\n")?;
                }
                writer.write_str(&format!(
                    "-- WARNING: circular foreign keys involving {}\n",
                    table.label
                ))?;
            }

            let qualified = match table.schema.is_empty() {
                true => db.quote_identifier(&table.name),
                false => format!(
                    "{}.{}",
                    db.quote_identifier(&table.schema),
                    db.quote_identifier(&table.name)
                ),
            };

            let insert_prefix = insert_batch_prefix(
                db,
                written_schema(db, &table.schema),
                &table.name,
                &table.columns,
            );
            let sql = select_star_sql(db, &table.schema, &table.name);
            let handle = services
                .queries
                // Full values: INSERTs must carry every value whole, never the
                // 8 KiB preview a grid paints.
                .execute_full_values(&profile_with_db(profile, database), None, &sql, 256)
                .await?;
            let mut events = handle.events;
            let mut batch: Vec<Vec<CellValue>> = Vec::with_capacity(batch_size);
            let mut batch_buf = String::new();
            let mut identity_on = false;
            let mut whole = true;

            loop {
                match events.recv().await.unwrap_or(QueryEvent::Cancelled) {
                    QueryEvent::Rows { rows, .. } => {
                        if cancel.load(Ordering::Relaxed) {
                            let _ = services.queries.cancel(&handle.task_id).await;
                            writer.cancel()?;
                            return Ok(cancelled_report(
                                rows_written,
                                warnings,
                                incomplete,
                                started,
                            ));
                        }
                        for row in rows {
                            batch.push(row);
                            if batch.len() >= batch_size {
                                flush_batch(
                                    &mut writer,
                                    db,
                                    table,
                                    &insert_prefix,
                                    &mut batch,
                                    &mut batch_buf,
                                    &mut identity_on,
                                    &qualified,
                                    &mut rows_written,
                                )?;
                            }
                        }
                        progress(DumpProgress {
                            phase: DumpPhase::Data,
                            object: table.label.clone(),
                            objects_done: structure_objects.len() + index,
                            objects_total,
                            rows_written,
                            bytes_written: writer.bytes_written,
                        });
                    }
                    QueryEvent::Error { message } => {
                        whole = false;
                        warnings.push(
                            sqlly_core::DisplayMessage::new(
                                "services.dump.warnings.table_data_failed",
                                format!("{} data: {message}", table.label),
                            )
                            .with_arg("table_name", table.label.clone())
                            .with_arg("detail", message),
                        );
                        break;
                    }
                    QueryEvent::Completed { .. } => break,
                    QueryEvent::Cancelled => {
                        whole = false;
                        warnings.push(
                            sqlly_core::DisplayMessage::new(
                                "services.dump.warnings.table_data_failed",
                                format!("{} data: {STOPPED_EARLY}", table.label),
                            )
                            .with_arg("table_name", table.label.clone())
                            .with_arg("detail", STOPPED_EARLY),
                        );
                        break;
                    }
                    _ => {}
                }
            }

            if !batch.is_empty() {
                flush_batch(
                    &mut writer,
                    db,
                    table,
                    &insert_prefix,
                    &mut batch,
                    &mut batch_buf,
                    &mut identity_on,
                    &qualified,
                    &mut rows_written,
                )?;
            }

            if !whole {
                writer.write_str(&format!("-- INCOMPLETE: {}\n", comment_safe(&table.label)))?;
                incomplete.push(table.label.clone());
            }

            if identity_on && let Some(off) = identity_guard(db, &qualified, false) {
                writer.write_str(&off)?;
                writer.write_str("\n")?;
            }

            if cyclic.contains(&table.label)
                && let Some(sql) = ncheck_sql(db, &table.schema, &table.name, true)
            {
                writer.write_str(&sql)?;
                writer.write_str("\n")?;
            }

            if opts.include_sequences && db.connection_kind() == ConnectionKind::PostgresWire {
                // The sequences this table's columns own (serial or
                // identity) go back to the source's value; one that could
                // not be read, or a column the catalog did not list, is
                // moved past the highest restored value instead.
                let mut covered: HashSet<&str> = HashSet::new();
                for sequence in pg_sequences.iter().flatten() {
                    let Some(owner) = &sequence.owner else {
                        continue;
                    };
                    if owner.schema != table.schema || owner.table != table.name {
                        continue;
                    }
                    covered.insert(owner.column.as_str());
                    if let Some(sql) = sequence.setval_sql(db) {
                        writer.write_str(&sql)?;
                        writer.write_str("\n")?;
                    } else if !sequence.readable {
                        writer.write_str(&pg_setval_from_max(db, table, &owner.column))?;
                    }
                }
                for col in &table.identity_columns {
                    if !covered.contains(col.as_str()) {
                        writer.write_str(&pg_setval_from_max(db, table, col))?;
                    }
                }
            }
            if opts.include_sequences && db.connection_kind() == ConnectionKind::DuckDbFile {
                for col in &table.identity_columns {
                    let key = (table.schema.clone(), table.name.clone(), col.clone());
                    match duckdb_sequences.get(&key) {
                        Some(sequence) => {
                            let stmt = crate::dump_render::duckdb_sequence_advance_sql(
                                db, &qualified, col, sequence,
                            );
                            writer.write_str(&stmt)?;
                            writer.write_str("\n")?;
                        }
                        None => writer.write_str(&format!(
                            "-- {}.{col}: sequence name not found in the catalog; advance it by hand if new rows collide\n",
                            table.label
                        ))?,
                    }
                }
            }

            write_separator_to_writer(&mut writer)?;
        }
    }

    for (obj, definition) in &after_data {
        write_object(
            &mut writer,
            db,
            opts,
            obj,
            definition,
            drops_up_front,
            &explicit_sequences,
        )?;
    }

    // Whatever the reason, an object without its definition is missing after a
    // restore.
    let missing_definitions: Vec<String> = fetched
        .iter()
        .chain(&after_data)
        .filter(|(_, definition)| !matches!(definition, Definition::Defined(_)))
        .map(|(obj, _)| obj.label.clone())
        .chain(rebuilt)
        .collect();

    progress(DumpProgress {
        phase: DumpPhase::Finishing,
        object: String::new(),
        objects_done: objects_total,
        objects_total,
        rows_written,
        bytes_written: writer.bytes_written,
    });

    // After all the rows: the sequences no column owns go back to their
    // values, and materialized views (created empty, before the data) are
    // filled.
    let mut post_data = String::new();
    if writes_data && db.connection_kind() == ConnectionKind::PostgresWire {
        if opts.include_sequences {
            for sequence in pg_sequences.iter().flatten() {
                if sequence.owner.is_none()
                    && schema_set.contains(sequence.schema.as_str())
                    && let Some(sql) = sequence.setval_sql(db)
                {
                    post_data.push_str(&sql);
                    post_data.push('\n');
                }
            }
        }
        let defined_labels: HashSet<&str> = if writes_structure {
            fetched
                .iter()
                .filter_map(|(o, d)| {
                    matches!(d, Definition::Defined(_)).then_some(o.label.as_str())
                })
                .collect()
        } else {
            HashSet::new()
        };
        for obj in &structure_objects {
            let created = !writes_structure || defined_labels.contains(obj.label.as_str());
            if obj.kind == ObjectKind::View && deps.matviews.contains(&obj.label) && created {
                post_data.push_str(&format!(
                    "REFRESH MATERIALIZED VIEW {}.{};\n",
                    db.quote_identifier(&obj.schema),
                    db.quote_identifier(&obj.name)
                ));
            }
        }
        if !post_data.is_empty() {
            post_data.push('\n');
        }
    }
    let epilogue = format!("{post_data}{}", script_closing(db, opts));
    let bytes_written = writer.bytes_written + epilogue.len() as u64;
    let complete = incomplete.is_empty() && missing_definitions.is_empty();
    let written = writer.finish(&epilogue, complete)?;

    Ok(DumpReport {
        files: written.files,
        saved_to: Some(written.saved_to),
        rows_written,
        bytes_written,
        warnings,
        incomplete,
        missing_definitions,
        elapsed_ms: started.elapsed().as_millis(),
        cancelled: false,
    })
}

/// A cancelled dump leaves no file, and an earlier one as it was.
fn cancelled_report(
    rows_written: u64,
    warnings: Vec<sqlly_core::DisplayMessage>,
    incomplete: Vec<String>,
    started: Instant,
) -> DumpReport {
    DumpReport {
        files: Vec::new(),
        saved_to: None,
        rows_written,
        bytes_written: 0,
        warnings,
        incomplete,
        missing_definitions: Vec::new(),
        elapsed_ms: started.elapsed().as_millis(),
        cancelled: true,
    }
}

const REBUILT: &str = "its stored definition could not be read; CHECK constraints, character sets, \
                       collations and table options are not in the dump";

fn definition_unavailable(object: &str, detail: &str) -> sqlly_core::DisplayMessage {
    sqlly_core::DisplayMessage::new(
        "services.dump.warnings.definition_unavailable",
        format!("{object}: {detail}"),
    )
    .with_arg("object_name", object)
    .with_arg("detail", detail)
}

/// The name of the DuckDB database to export, once a connection has been seen
/// to be in it. `database` can also be the path of the file, or empty: then it
/// is the connection's own file, even if the startup SQL went elsewhere.
async fn duckdb_database(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
) -> StudioResult<String> {
    let database = database.trim();
    let path = sqlly_engines::duckdb::database_path(profile)?;
    let named = if database.is_empty() || database == path {
        let sql = "SELECT current_database(), database_name, path FROM duckdb_databases() WHERE NOT internal ORDER BY database_oid";
        let own = sqlly_core::ConnectionProfile {
            database: None,
            server: path.clone(),
            ..profile.clone()
        };
        let rows = crate::ddl::collect_rows(services.queries.as_ref(), own, sql).await?;
        let text = |row: &Vec<CellValue>, at: usize| match row.get(at) {
            Some(CellValue::String(text)) => Some(text.clone()),
            _ => None,
        };
        let real = |path: &str| fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
        rows.iter()
            .find(|row| match text(row, 2) {
                Some(file) => real(&file) == real(&path),
                None => path == sqlly_engines::duckdb::MEMORY_DATABASE,
            })
            .and_then(|row| text(row, 1))
            .or_else(|| rows.first().and_then(|row| text(row, 0)))
            .unwrap_or_default()
    } else {
        database.to_string()
    };
    let rows = crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, &named),
        "SELECT current_database()",
    )
    .await?;
    let current = match rows.first().and_then(|row| row.first()) {
        Some(CellValue::String(name)) => name.clone(),
        _ => String::new(),
    };
    if named.is_empty() || !current.eq_ignore_ascii_case(&named) {
        return Err(StudioError::InvalidInputMessage(
            sqlly_core::DisplayMessage::new(
                "services.dump.other_database",
                format!(
                    "The connection is in the database “{current}” instead of “{named}”, so nothing was exported. Check its startup SQL."
                ),
            )
            .with_arg("current", current)
            .with_arg("database", named),
        ));
    }
    Ok(current)
}

/// The schema to write in front of a name. On MySQL that would be the source
/// database, which the script must not touch when it is run in another one.
fn written_schema(db: DatabaseType, schema: &str) -> Option<&str> {
    (db.connection_kind() != ConnectionKind::MySqlWire).then_some(schema)
}

/// Write one object's definition, with its DROP when asked for.
fn write_object(
    writer: &mut DumpWriter,
    db: DatabaseType,
    opts: &DumpOptions,
    obj: &DumpObject,
    definition: &Definition,
    drops_up_front: bool,
    explicit_sequences: &[PgSequence],
) -> StudioResult<()> {
    writer.open_part("structure", &obj.label)?;
    match definition {
        Definition::Defined(text) => {
            if opts.drop_if_exists && !drops_up_front {
                let drop = drop_statement(
                    db,
                    obj.kind.clone(),
                    written_schema(db, &obj.schema),
                    &obj.name,
                );
                writer.write_str(&drop)?;
                writer.write_str("\n")?;
                write_separator_to_writer(writer)?;
            }
            writer.write_str(text)?;
            if !text.ends_with('\n') {
                writer.write_str("\n")?;
            }
            if obj.kind == ObjectKind::Table {
                // An explicit sequence a column owns: once the table
                // exists, hand the sequence to it as the source had it.
                for sequence in explicit_sequences {
                    if let Some(owner) = &sequence.owner
                        && owner.schema == obj.schema
                        && owner.table == obj.name
                        && let Some(sql) = sequence.owned_by_sql(db)
                    {
                        writer.write_str(&sql)?;
                        writer.write_str("\n")?;
                    }
                }
            }
        }
        Definition::Skipped(err) => {
            writer.write_str(&format!("-- SKIPPED: {}\n", comment_safe(err)))?;
        }
    }
    write_separator_to_writer(writer)?;
    Ok(())
}

/// One structure object's definition, read before anything is written.
enum Definition {
    /// The script text, ready to write.
    Defined(String),
    /// The definition could not be read; written as a `-- SKIPPED:` note.
    Skipped(String),
}

/// PostgreSQL's creation order: functions and procedures that name no
/// relation first (their bodies are not checked at creation, and a table
/// default or a trigger may call them), then the tables, then views and
/// the routines whose signature or body names a relation, each after what
/// it depends on, then triggers. Without dependencies the views keep their
/// order, before those routines.
fn pg_creation_order(
    tables: Vec<DumpObject>,
    views: Vec<DumpObject>,
    routines: Vec<DumpObject>,
    deps: &PgDependencies,
) -> Vec<DumpObject> {
    let (triggers, routines): (Vec<_>, Vec<_>) = routines
        .into_iter()
        .partition(|r| r.kind == ObjectKind::Trigger);
    let (late_routines, early_routines): (Vec<_>, Vec<_>) = routines
        .into_iter()
        .partition(|r| deps.relation_routines.contains(&r.label));
    let late: Vec<DumpObject> = views.into_iter().chain(late_routines).collect();
    let labels: Vec<String> = late.iter().map(|o| o.label.clone()).collect();
    let mut out = early_routines;
    out.extend(tables);
    out.extend(
        dependency_order(&labels, &deps.edges)
            .into_iter()
            .map(|i| late[i].clone()),
    );
    out.extend(triggers);
    out
}

/// PostgreSQL's object DROPs, in reverse creation order (dependents first:
/// views before the tables they read, tables before the functions their
/// defaults and triggers call), for the objects whose CREATE the dump
/// writes. Triggers are left out: they go with their table.
fn pg_object_drops(
    db: DatabaseType,
    fetched: &[(DumpObject, Definition)],
    deps: &PgDependencies,
) -> Vec<String> {
    fetched
        .iter()
        .rev()
        .filter(|(obj, def)| {
            matches!(def, Definition::Defined(_)) && obj.kind != ObjectKind::Trigger
        })
        .map(|(obj, _)| {
            if obj.kind == ObjectKind::View && deps.matviews.contains(&obj.label) {
                format!(
                    "DROP MATERIALIZED VIEW IF EXISTS {}.{};",
                    db.quote_identifier(&obj.schema),
                    db.quote_identifier(&obj.name)
                )
            } else {
                drop_statement(db, obj.kind.clone(), Some(&obj.schema), &obj.name)
            }
        })
        .collect()
}

/// The old fallback for a column's sequence: past the highest value
/// restored (1 for an empty table).
fn pg_setval_from_max(db: DatabaseType, table: &TableDumpInfo, column: &str) -> String {
    let q = match table.schema.is_empty() {
        true => db.quote_identifier(&table.name),
        false => format!(
            "{}.{}",
            db.quote_identifier(&table.schema),
            db.quote_identifier(&table.name)
        ),
    };
    format!(
        "SELECT setval(pg_get_serial_sequence({}, {}), COALESCE(MAX({}), 1)) FROM {q};\n",
        db.string_literal(&q),
        db.string_literal(column),
        db.quote_identifier(column)
    )
}

/// The row count of a PostgreSQL table that really has no columns; `None`
/// when it has columns after all (the catalog listing missed them) or the
/// read fails, so the caller skips it with a warning as before.
async fn pg_zero_column_row_count(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    table: &TableDumpInfo,
) -> Option<u64> {
    let sql = pg_zero_column_rows_sql(profile.database_type, &table.schema, &table.name);
    let rows = crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        &sql,
    )
    .await
    .ok()?;
    let row = rows.first()?;
    let number = |cell: Option<&CellValue>| match cell? {
        CellValue::I64(n) => u64::try_from(*n).ok(),
        CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    let count = number(row.first())?;
    (number(row.get(1))? == 0).then_some(count)
}

/// PostgreSQL's installed extensions. A failed read degrades to a
/// warning: the restore then needs them created by hand first.
async fn load_pg_extensions(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> Vec<PgExtension> {
    match crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        PG_EXTENSIONS_SQL,
    )
    .await
    {
        Ok(rows) => parse_pg_extensions(&rows),
        Err(err) => {
            warnings.push(
                sqlly_core::DisplayMessage::new(
                    "services.dump.warnings.extensions_unavailable",
                    format!(
                        "installed extensions unavailable, create them before restoring: {err}"
                    ),
                )
                .with_arg("detail", err.to_string()),
            );
            Vec::new()
        }
    }
}

/// PostgreSQL's sequences (see [`pg_sequences_sql`]). `None` on a failed
/// read, with a warning: the dump then moves column sequences past the
/// highest restored value, as before, and creates no sequences itself.
async fn load_pg_sequences(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> Option<Vec<PgSequence>> {
    match crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        &pg_sequences_sql(),
    )
    .await
    {
        Ok(rows) => Some(parse_pg_sequences(&rows)),
        Err(err) => {
            warnings.push(
                sqlly_core::DisplayMessage::new(
                    "services.dump.warnings.sequences_unavailable",
                    format!(
                        "sequences unavailable, create them and set their values by hand: {err}"
                    ),
                )
                .with_arg("detail", err.to_string()),
            );
            None
        }
    }
}

/// What PostgreSQL's views and routines depend on. `None` on a failed
/// read, with a warning: the dump then keeps its plain order (tables,
/// views by name, routines by name).
async fn load_pg_dependencies(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> Option<PgDependencies> {
    match crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        PG_DEPENDENCIES_SQL,
    )
    .await
    {
        Ok(rows) => Some(parse_pg_dependencies(&rows)),
        Err(err) => {
            warnings.push(
                sqlly_core::DisplayMessage::new(
                    "services.dump.warnings.dependencies_unavailable",
                    format!(
                        "object dependencies unavailable, views and routines are written by name: {err}"
                    ),
                )
                .with_arg("detail", err.to_string()),
            );
            None
        }
    }
}

fn write_separator_to_writer(writer: &mut DumpWriter) -> StudioResult<()> {
    let end = batch_end(writer.db, writer.guarded);
    writer.write_str(&end)
}

/// The source database's character set and collation (MySQL/MariaDB) or
/// collation (SQL Server), for CREATE DATABASE. Read from server functions
/// and variables so no catalog query is needed; a failed read degrades to a
/// warning and the server defaults.
async fn load_database_defaults(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> DatabaseDefaults {
    let sql = match profile.database_type.connection_kind() {
        ConnectionKind::MySqlWire => "SELECT @@character_set_database, @@collation_database",
        ConnectionKind::Tds => {
            "SELECT NULL, CONVERT(nvarchar(128), DATABASEPROPERTYEX(DB_NAME(), 'Collation'))"
        }
        _ => return DatabaseDefaults::default(),
    };
    match crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        sql,
    )
    .await
    {
        Ok(rows) => {
            let text = |i: usize| match rows.first().and_then(|row| row.get(i)) {
                Some(CellValue::String(s)) if !s.is_empty() => Some(s.clone()),
                _ => None,
            };
            DatabaseDefaults {
                charset: text(0),
                collation: text(1),
            }
        }
        Err(err) => {
            warnings.push(
                sqlly_core::DisplayMessage::new(
                    "services.dump.warnings.database_defaults_unavailable",
                    format!(
                        "database character set and collation unavailable, CREATE DATABASE uses the server defaults: {err}"
                    ),
                )
                .with_arg("detail", err.to_string()),
            );
            DatabaseDefaults::default()
        }
    }
}

/// Labels of the objects an extension or the engine owns inside user
/// schemas (see [`engine_owned_objects_sql`]). A failed read degrades to a
/// warning and an unfiltered dump.
async fn load_engine_owned(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> BTreeSet<String> {
    let Some(sql) = engine_owned_objects_sql(profile.database_type) else {
        return BTreeSet::new();
    };
    match crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        sql,
    )
    .await
    {
        Ok(rows) => engine_owned_labels(&rows),
        Err(err) => {
            warnings.push(
                sqlly_core::DisplayMessage::new(
                    "services.dump.warnings.engine_objects_unavailable",
                    format!(
                        "could not tell extension and system objects apart, the dump may include some: {err}"
                    ),
                )
                .with_arg("detail", err.to_string()),
            );
            BTreeSet::new()
        }
    }
}

/// PostgreSQL's user-defined types in the dumped `schemas`. A failed read
/// degrades to a warning: the tables are still written, and a restore
/// needs the types created by hand first.
async fn load_pg_user_types(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    schemas: &[String],
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> Vec<PgUserType> {
    match crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        PG_USER_TYPES_SQL,
    )
    .await
    {
        Ok(rows) => parse_pg_user_types(&rows)
            .into_iter()
            .filter(|t| schemas.contains(&t.schema))
            .collect(),
        Err(err) => {
            warnings.push(
                sqlly_core::DisplayMessage::new(
                    "services.dump.warnings.user_types_unavailable",
                    format!("user-defined types unavailable, create them before restoring: {err}"),
                )
                .with_arg("detail", err.to_string()),
            );
            Vec::new()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn flush_batch(
    writer: &mut DumpWriter,
    db: DatabaseType,
    table: &TableDumpInfo,
    insert_prefix: &str,
    batch: &mut Vec<Vec<CellValue>>,
    batch_buf: &mut String,
    identity_on: &mut bool,
    qualified: &str,
    rows_written: &mut u64,
) -> StudioResult<()> {
    if batch.is_empty() {
        return Ok(());
    }
    if !table.identity_columns.is_empty()
        && !*identity_on
        && let Some(on) = identity_guard(db, qualified, true)
    {
        writer.write_str(&on)?;
        writer.write_str("\n")?;
        *identity_on = true;
    }
    *rows_written += batch.len() as u64;
    batch_buf.clear();
    render_insert_batch_with_prefix_into(batch_buf, db, insert_prefix, batch);
    batch_buf.push('\n');
    writer.write_str(batch_buf)?;
    batch.clear();
    Ok(())
}

/// Where a MySQL/MariaDB trigger fires: `(table, timing, event, action
/// order)`, keyed by the trigger's dump label.
type TriggerFiring = (String, String, String, i64);

/// Every MySQL/MariaDB trigger's firing position. Triggers sharing a table,
/// timing and event fire in ACTION_ORDER, and their definitions name the
/// trigger they `FOLLOWS`, so the dump must create them in that order (a
/// `FOLLOWS` naming a trigger not created yet fails). A failed read degrades
/// to a warning and the alphabetical order.
async fn load_mysql_trigger_order(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> HashMap<String, TriggerFiring> {
    const SQL: &str = "SELECT trigger_schema, trigger_name, event_object_table, action_timing, \
        event_manipulation, action_order FROM information_schema.triggers \
        WHERE trigger_schema = DATABASE()";
    let mut out = HashMap::new();
    match crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        SQL,
    )
    .await
    {
        Ok(rows) => {
            for row in rows {
                let text = |i: usize| match row.get(i) {
                    Some(CellValue::String(s)) => s.clone(),
                    Some(CellValue::I64(n)) => n.to_string(),
                    _ => String::new(),
                };
                let order = text(5).parse().unwrap_or(0);
                out.insert(
                    table_key(&text(0), &text(1)),
                    (text(2), text(3), text(4), order),
                );
            }
        }
        Err(err) => warnings.push(
            sqlly_core::DisplayMessage::new(
                "services.dump.warnings.trigger_order_unavailable",
                format!("trigger firing order unavailable, triggers are written by name: {err}"),
            )
            .with_arg("detail", err.to_string()),
        ),
    }
    out
}

/// Move the triggers after the other programmable objects (a trigger may
/// call a routine) in firing order: by table, timing and event, then action
/// order. Everything else keeps its place.
fn sort_triggers_by_firing_order(
    routines: &mut [DumpObject],
    firing: &HashMap<String, TriggerFiring>,
) {
    if firing.is_empty() {
        return;
    }
    routines.sort_by_key(|obj| {
        let is_trigger = obj.kind == ObjectKind::Trigger;
        let position = if is_trigger {
            firing.get(&obj.label).cloned()
        } else {
            None
        };
        (is_trigger, position)
    });
}

/// DuckDB's identity columns are sequence defaults; the catalog holds the
/// sequence name inside `column_default` (`nextval('orders_id')`). Keyed by
/// `(schema, table, column)`; a failed read degrades to a warning so the
/// dump still writes every row.
async fn load_duckdb_sequences(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> HashMap<(String, String, String), String> {
    const SQL: &str = "SELECT schema_name, table_name, column_name, \
        regexp_extract(column_default, 'nextval\\(''([^'']+)''\\)', 1) AS sequence_name \
        FROM duckdb_columns() WHERE database_name = current_database() \
        AND column_default LIKE 'nextval(%'";
    let mut out = HashMap::new();
    match crate::ddl::collect_rows(
        services.queries.as_ref(),
        profile_with_db(profile, database),
        SQL,
    )
    .await
    {
        Ok(rows) => {
            for row in rows {
                let text = |i: usize| match row.get(i) {
                    Some(CellValue::String(s)) => s.clone(),
                    _ => String::new(),
                };
                let sequence = text(3);
                if !sequence.is_empty() {
                    out.insert((text(0), text(1), text(2)), sequence);
                }
            }
        }
        Err(err) => warnings.push(
            sqlly_core::DisplayMessage::new(
                "services.dump.warnings.sequence_defaults_unavailable",
                format!("sequence defaults unavailable: {err}"),
            )
            .with_arg("detail", err.to_string()),
        ),
    }
    out
}

async fn load_columns(
    services: &Services,
    profile: &sqlly_core::ConnectionProfile,
    database: &str,
    tables: &[DumpObject],
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
) -> StudioResult<HashMap<String, Vec<BulkColumnRow>>> {
    let mut out: HashMap<String, Vec<BulkColumnRow>> = HashMap::new();
    match services.metadata.list_all_columns(profile, database).await {
        Ok(rows) => {
            for row in rows {
                let key = table_key(&row.schema, &row.object);
                out.entry(key).or_default().push(row);
            }
        }
        Err(StudioError::NotImplemented(_)) => {
            for table in tables {
                match services
                    .metadata
                    .list_columns(profile, database, &table.schema, &table.name)
                    .await
                {
                    Ok(nodes) => {
                        let cols = nodes
                            .into_iter()
                            .map(|n| BulkColumnRow {
                                schema: table.schema.clone(),
                                object: table.name.clone(),
                                column: n.name,
                                type_name: n.detail,
                                nullable: None,
                                is_identity: false,
                            })
                            .collect();
                        out.insert(table.label.clone(), cols);
                    }
                    Err(err) => warnings.push(
                        sqlly_core::DisplayMessage::new(
                            "services.dump.warnings.columns_unavailable",
                            format!("{} columns: {err}", table.label),
                        )
                        .with_arg("table_name", table.label.clone())
                        .with_arg("detail", err.to_string()),
                    ),
                }
            }
        }
        Err(err) => return Err(err),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{
        Definition, DumpObject, DumpWriter, apply_structure_order, sort_triggers_by_firing_order,
        write_object,
    };
    use crate::dump_render::{DumpLayout, DumpOptions};
    use sqlly_lang::sqlmodel::DatabaseType;
    use tempfile::tempdir;

    #[test]
    fn file_per_object_creates_layout_dirs() {
        let dir = tempdir().unwrap();
        let mut writer = DumpWriter::new(
            DatabaseType::Postgres,
            DumpLayout::FilePerObject,
            dir.path(),
        )
        .unwrap();
        writer.open_part("structure", "dbo.customers").unwrap();
        writer.write_str("CREATE TABLE t;\n").unwrap();
        writer.finish("", true).unwrap();
        assert!(dir.path().join("structure").exists());
        assert!(dir.path().join("data").exists());
    }

    #[test]
    fn a_line_break_in_an_error_does_not_end_the_comment() {
        let dir = tempdir().unwrap();
        let output = dir.path().join("dump.sql");
        let db = DatabaseType::Postgres;
        let mut writer = DumpWriter::new(db, DumpLayout::SingleFile, &output).unwrap();
        writer.write_header("", "").unwrap();
        write_object(
            &mut writer,
            db,
            &DumpOptions::default(),
            &dump_obj("report", sqlly_core::ObjectKind::View),
            &Definition::Skipped("no access\r\nDROP TABLE orders;\rDROP TABLE audit;".into()),
            false,
            &[],
        )
        .unwrap();
        writer.finish("", true).unwrap();
        let script = std::fs::read_to_string(output).unwrap();
        assert!(script.contains("-- SKIPPED: no access"), "{script}");
        let mut lines = script.split(['\r', '\n']).map(str::trim);
        assert!(
            lines.all(|line| line.is_empty() || line.starts_with("--")),
            "{script}"
        );
    }

    fn dump_obj(name: &str, kind: sqlly_core::ObjectKind) -> DumpObject {
        DumpObject {
            schema: "dbo".into(),
            name: name.into(),
            kind,
            label: format!("dbo.{name}"),
        }
    }

    /// Alphabetical order would create `a_second` before `z_first`, and its
    /// `FOLLOWS z_first` would then name a trigger that does not exist yet.
    #[test]
    fn mysql_triggers_are_written_in_firing_order_after_routines() {
        use sqlly_core::ObjectKind;
        let mut routines = vec![
            dump_obj("a_second", ObjectKind::Trigger),
            dump_obj("b_proc", ObjectKind::StoredProcedure),
            dump_obj("m_other_table", ObjectKind::Trigger),
            dump_obj("q_third", ObjectKind::Trigger),
            dump_obj("z_first", ObjectKind::Trigger),
        ];
        let at = |table: &str, order: i64| {
            (
                table.to_string(),
                "BEFORE".to_string(),
                "INSERT".to_string(),
                order,
            )
        };
        let firing = std::collections::HashMap::from([
            ("dbo.z_first".to_string(), at("orders", 1)),
            ("dbo.a_second".to_string(), at("orders", 2)),
            ("dbo.q_third".to_string(), at("orders", 3)),
            ("dbo.m_other_table".to_string(), at("customers", 1)),
        ]);
        sort_triggers_by_firing_order(&mut routines, &firing);
        let names: Vec<&str> = routines.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["b_proc", "m_other_table", "z_first", "a_second", "q_third"]
        );
    }

    /// The pipeline's own order puts views and routines alphabetically; an
    /// explicit order (a Deploy Cart's dependency order) replaces it, and
    /// anything the order doesn't name keeps its place after the named ones.
    #[test]
    fn explicit_structure_order_replaces_alphabetical_views_and_routines() {
        use sqlly_core::ObjectKind as K;
        let mut objects = vec![
            dump_obj("customers", K::Table),
            dump_obj("orders", K::Table),
            dump_obj("v_a_summary", K::View),
            dump_obj("v_b_base", K::View),
            dump_obj("fn_total", K::ScalarFunction),
            dump_obj("fn_total", K::ScalarFunction),
            dump_obj("p_unlisted", K::StoredProcedure),
        ];
        let order: Vec<String> = [
            "dbo.customers",
            "dbo.orders",
            "dbo.fn_total",
            "dbo.v_b_base",
            "dbo.v_a_summary",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        apply_structure_order(&mut objects, &order);
        let labels: Vec<&str> = objects.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "dbo.customers",
                "dbo.orders",
                "dbo.fn_total",
                "dbo.fn_total",
                "dbo.v_b_base",
                "dbo.v_a_summary",
                "dbo.p_unlisted",
            ]
        );
    }
}
