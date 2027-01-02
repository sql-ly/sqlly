//! Workbench host for SQLLY Diagram Studio tabs.
//!
//! Owns the per-tab [`DiagramStudioView`], its injected [`DiagramCanvas`],
//! the local authoritative [`Room`] pump, local persistence through
//! [`DiagramRepository`], native file-dialog [`DiagramIoHooks`],
//! schema-introspection materialization from [`sqlly_services::metadata`],
//! host-level modal flows (Diagram Library and consent-gated AI-Assisted DDL
//! Conversion), and the comparison with the database (`sync`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, InteractiveElement as _,
    IntoElement as _, MouseDownEvent, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::{ActiveTheme, Disableable as _, Sizable as _};
use sqlly_core::DatabaseType;
use sqlly_diagram_client::{ClientEvent, DiagramSession, SessionConfig};
use sqlly_diagram_geometry::layout::{LayoutMode, LayoutOptions};
use sqlly_diagram_introspection::{ImportResult, materialize_diagram};
use sqlly_diagram_io::ai_convert::{
    AiConversionOptions, AiConversionProposal, AiRedactionOptions, build_ai_conversion_request,
    validate_ai_conversion_response,
};
use sqlly_diagram_io::sql::DiagnosticSeverity;
use sqlly_diagram_model::{
    ActorId, Diagram, DiagramId, Dialect, EntityId, LogicalPx, NameComparison, Point as ModelPoint,
    Schema, SchemaId, SessionId,
};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::{Room, RoomConfig, RoomOutput, SessionJoin};
#[cfg(target_arch = "wasm32")]
use sqlly_diagram_storage::FixedClock;
use sqlly_diagram_storage::{
    BackupInfo, DiagramRecord, DiagramRepository, DiagramSummary, MemoryRepository,
    SourceConnectionMapping, StorageError,
};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_diagram_storage::{SqliteRepository, SystemClock};
use sqlly_diagram_ui_gpui::canvas::DiagramCanvas;
use sqlly_diagram_ui_gpui::panels::{
    Clock, ExportArtifact, ExportFormat, ImportFormat, ImportPayload,
};
use sqlly_diagram_ui_gpui::studio::{DiagramIoHooks, DiagramStudioView, StudioEvent};
use uuid::Uuid;

use crate::app::StatusLevel;

#[cfg(not(target_arch = "wasm32"))]
mod sync;
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::app) use sync::read_catalog;

const ALL_DIALECTS: [Dialect; 7] = [
    Dialect::Postgres,
    Dialect::SqlServer,
    Dialect::MySql,
    Dialect::MariaDb,
    Dialect::Sqlite,
    Dialect::CockroachDb,
    Dialect::ClickHouse,
];

fn dialect_label(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => "PostgreSQL",
        Dialect::SqlServer => "SQL Server",
        Dialect::MySql => "MySQL",
        Dialect::MariaDb => "MariaDB",
        Dialect::Sqlite => "SQLite",
        Dialect::CockroachDb => "CockroachDB",
        Dialect::ClickHouse => "ClickHouse",
    }
}

/// Live database scope remembered for a diagram so F26 schema refresh can
/// re-introspect the exact connection, database, and schema/table filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSourceBinding {
    /// Local connection profile UUID string (a reference, never a secret).
    pub connection_ref: Option<String>,
    /// Target database name.
    pub database: String,
    /// SQL dialect of the live source.
    pub dialect: Dialect,
    /// Optional schema scope filter.
    pub schema_filter: Option<String>,
    /// Optional focused `(schema, table)` scope filter.
    pub table_filter: Option<(String, String)>,
}

/// Events emitted by [`DiagramStudioHost`] back to the workbench shell.
#[derive(Clone, Debug)]
pub enum DiagramHostEvent {
    /// A localized status message to display in the workbench status bar.
    Status { level: StatusLevel, message: String },
    /// The hosted diagram's title changed (for example after an import or rename).
    TitleChanged(String),
    /// User requested a live schema refresh against the diagram's bound source.
    RefreshRequested(LiveSourceBinding),
    /// The user asked for the migration script of a comparison.
    #[cfg(not(target_arch = "wasm32"))]
    MigrationRequested(Arc<sync::MigrationRequest>),
    /// User explicitly consented and requested AI-assisted DDL conversion via
    /// SQLLY's configured AI provider.
    AiConvertRequested {
        target_dialect: Dialect,
        prompt: String,
    },
}

/// Maps SQLLY's connection [`DatabaseType`] to the closest Diagram Studio
/// [`Dialect`].
pub fn dialect_for_database_type(db: DatabaseType) -> Dialect {
    match db {
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => Dialect::SqlServer,
        DatabaseType::CockroachDb => Dialect::CockroachDb,
        DatabaseType::Postgres
        | DatabaseType::YugabyteDb
        | DatabaseType::AmazonAuroraPostgres
        | DatabaseType::AmazonRdsPostgres
        | DatabaseType::AzurePostgresFlexible
        | DatabaseType::CloudSqlPostgres
        | DatabaseType::Neon
        | DatabaseType::Supabase
        | DatabaseType::WarehousePg => Dialect::Postgres,
        DatabaseType::MariaDb => Dialect::MariaDb,
        DatabaseType::MySql
        | DatabaseType::AmazonAurora
        | DatabaseType::AmazonRds
        | DatabaseType::AzureMySqlFlexible
        | DatabaseType::CloudSqlMySql
        | DatabaseType::PlanetScale
        | DatabaseType::TiDb => Dialect::MySql,
        DatabaseType::Sqlite | DatabaseType::LibSql | DatabaseType::DuckDb => Dialect::Sqlite,
        DatabaseType::ClickHouse => Dialect::ClickHouse,
        _ => Dialect::Postgres,
    }
}

/// Default schema name seeded into a blank diagram for `dialect`.
fn default_schema_name(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "dbo",
        Dialect::Postgres | Dialect::CockroachDb | Dialect::MySql | Dialect::MariaDb => "public",
        Dialect::Sqlite => "main",
        Dialect::ClickHouse => "default",
    }
}

/// Builds a fresh blank diagram with a default schema so adding entities works
/// immediately.
pub fn build_blank_diagram(name: impl Into<String>, dialect: Dialect) -> Diagram {
    let diagram_id = DiagramId::new(Uuid::new_v4());
    let mut diagram = Diagram::new(diagram_id, name, dialect);
    let schema_id = SchemaId::new(Uuid::new_v4());
    diagram.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: None,
            name: default_schema_name(dialect).to_owned(),
            comment: None,
            comparison: NameComparison::from_dialect(dialect),
        },
    );
    diagram
}

/// Runs deterministic dependency-layered auto-layout over all entities in
/// `diagram`, writing computed positions into `diagram.layout.positions`.
pub fn apply_auto_layout(diagram: &mut Diagram) {
    let nodes: Vec<EntityId> = diagram.entities.keys().copied().collect();
    if nodes.is_empty() {
        return;
    }
    let edges: Vec<(EntityId, EntityId)> = diagram
        .relationships
        .values()
        .map(|r| (r.source_entity, r.target_entity))
        .collect();
    let empty_drag = BTreeMap::new();
    let sizes = nodes
        .iter()
        .filter_map(|&id| {
            sqlly_diagram_scene::card_rect(diagram, id, &empty_drag).map(|rect| (id, rect.size))
        })
        .collect();
    let options = LayoutOptions {
        mode: LayoutMode::DependencyLayered,
        ..LayoutOptions::default()
    };
    if let Ok(positions) =
        sqlly_diagram_geometry::layout::layout(&nodes, &edges, &sizes, &options, &|_| true)
    {
        for (entity, point) in positions {
            diagram.layout.positions.insert(
                entity,
                ModelPoint {
                    x: LogicalPx(point.x.raw()),
                    y: LogicalPx(point.y.raw()),
                },
            );
        }
    }
}

/// Places only newly added entities that have no existing position, preserving
/// all existing entity coordinates verbatim.
#[cfg(not(target_arch = "wasm32"))]
fn place_new_entities_preserving_layout(diagram: &mut Diagram, added: &[EntityId]) {
    if added.is_empty() {
        return;
    }
    let mut max_right = 40i64;
    let mut top_y = 40i64;
    let mut found_existing = false;
    for (eid, pos) in &diagram.layout.positions {
        if !added.contains(eid) {
            max_right = max_right.max(pos.x.0 + 280 * 16);
            if !found_existing {
                top_y = pos.y.0;
                found_existing = true;
            } else {
                top_y = top_y.min(pos.y.0);
            }
        }
    }
    let start_x = if found_existing { max_right } else { 40 * 16 };
    for (idx, eid) in added.iter().enumerate() {
        if diagram.layout.positions.contains_key(eid) {
            continue;
        }
        let col = i64::try_from(idx % 3).unwrap_or(0);
        let row = i64::try_from(idx / 3).unwrap_or(0);
        diagram.layout.positions.insert(
            *eid,
            ModelPoint {
                x: LogicalPx(start_x + col * 280 * 16),
                y: LogicalPx(top_y + row * 220 * 16),
            },
        );
    }
}

/// Process-wide shared repository handle so opening multiple Diagram Studio
/// tabs never calls `SqliteRepository::open` repeatedly.
static SHARED_REPOSITORY: OnceLock<Arc<dyn DiagramRepository>> = OnceLock::new();

/// Opens (or returns the process-wide shared) local diagram repository: SQLite
/// at `<data_dir>/SQLLY/diagrams.sqlite` on native targets, falling back to
/// [`MemoryRepository`] on failure or WASM.
fn open_repository() -> Arc<dyn DiagramRepository> {
    Arc::clone(SHARED_REPOSITORY.get_or_init(|| {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let clock: Arc<dyn sqlly_diagram_storage::Clock> = Arc::new(SystemClock);
            // Tests stay out of the real home directory.
            let data_dir = dirs::data_dir().filter(|_| !cfg!(test));
            if let Some(dir) = data_dir.map(|d| d.join("SQLLY")) {
                if let Err(err) = std::fs::create_dir_all(&dir) {
                    tracing::warn!(%err, "failed to create SQLLY data directory for diagrams.sqlite");
                } else {
                    let db_path = dir.join("diagrams.sqlite");
                    match SqliteRepository::open(&db_path, clock.clone()) {
                        Ok(repo) => return Arc::new(repo),
                        Err(err) => {
                            tracing::warn!(%err, path = %db_path.display(), "failed to open diagrams.sqlite; falling back to in-memory repository");
                        }
                    }
                }
            }
            Arc::new(MemoryRepository::new(clock))
        }
        #[cfg(target_arch = "wasm32")]
        {
            Arc::new(MemoryRepository::new(Arc::new(FixedClock::new(0))))
        }
    }))
}

fn current_unix_millis() -> u64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

fn persist_diagram(repo: &dyn DiagramRepository, diagram: &Diagram) -> Result<(), StorageError> {
    persist_diagram_with_timestamp(repo, diagram).map(|_| ())
}

/// Persists `diagram` directly without the doomed `snapshot_now` -> `open` ->
/// `2x canonical_hash` -> `Invalid` round-trip (the host runs an in-memory
/// `Room` without appending per-edit event rows to `repo`). Returns the
/// persisted `updated_at_millis` timestamp.
fn persist_diagram_with_timestamp(
    repo: &dyn DiagramRepository,
    diagram: &Diagram,
) -> Result<u64, StorageError> {
    let updated_at_millis = current_unix_millis();
    let record = DiagramRecord {
        id: diagram.id,
        name: diagram.name.clone(),
        dialect: diagram.dialect,
        head_revision: 0,
        snapshot_revision: 0,
        format_version: diagram.format_version,
        updated_at_millis,
    };
    match repo.record(diagram.id) {
        Err(StorageError::UnknownDiagram { .. }) => {
            repo.create(record, diagram)?;
            Ok(updated_at_millis)
        }
        Ok(_) => {
            let existing_mapping = repo.load_source_connections(diagram.id).ok().flatten();
            let _ = repo.delete(diagram.id);
            repo.create(record, diagram)?;
            if let Some(mapping) = existing_mapping
                && !mapping.is_empty()
            {
                let _ = repo.save_source_connections(diagram.id, &mapping);
            }
            Ok(updated_at_millis)
        }
        Err(err) => Err(err),
    }
}

fn save_source_binding_mapping(
    repo: &dyn DiagramRepository,
    diagram: &Diagram,
    binding: &LiveSourceBinding,
) {
    let Some(conn_ref) = binding
        .connection_ref
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if diagram.sources.is_empty() {
        return;
    }
    let mut mapping = SourceConnectionMapping::new();
    for &source_id in diagram.sources.keys() {
        mapping.insert(source_id, conn_ref.to_owned());
    }
    if repo.record(diagram.id).is_err() {
        let _ = persist_diagram(repo, diagram);
    }
    if let Err(err) = repo.save_source_connections(diagram.id, &mapping) {
        tracing::warn!(%err, "failed to save diagram source connection mapping");
    }
}

fn infer_source_binding(
    repo: &dyn DiagramRepository,
    diagram: &Diagram,
) -> Option<LiveSourceBinding> {
    let saved_mapping = repo.load_source_connections(diagram.id).ok().flatten();
    let (source_id, source) = diagram.sources.iter().next()?;
    let connection_ref = saved_mapping
        .as_ref()
        .and_then(|m| m.get(*source_id).map(str::to_owned))
        .or_else(|| source.connection_ref.clone());
    if connection_ref.is_none() || source.catalog.trim().is_empty() {
        return None;
    }
    Some(LiveSourceBinding {
        connection_ref,
        database: source.catalog.clone(),
        dialect: diagram.dialect,
        schema_filter: None,
        table_filter: None,
    })
}

fn export_suffix(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::NativeContainer => ".sqllydiagram",
        ExportFormat::Json => ".sqllydiagram.json",
        ExportFormat::Svg => ".svg",
        ExportFormat::Png => ".png",
        ExportFormat::SqlDdl => ".sql",
        ExportFormat::Dbml => ".dbml",
        ExportFormat::DesignText => ".sqllydesign",
    }
}

type PendingStatusSlot = Arc<Mutex<Vec<(StatusLevel, String)>>>;
type EntityCountCache = Arc<Mutex<HashMap<DiagramId, (u64, usize)>>>;

fn build_io_hooks(
    repo: Arc<dyn DiagramRepository>,
    saved: Arc<AtomicBool>,
    pending_status: PendingStatusSlot,
    entity_count_cache: EntityCountCache,
) -> DiagramIoHooks {
    let save_repo = repo;
    let save_flag = saved;
    let save_status = pending_status.clone();
    let save_cache = entity_count_cache;
    let save_diagram = Arc::new(move |diagram: &Diagram| {
        if save_flag.load(Ordering::SeqCst) && save_repo.record(diagram.id).is_ok() {
            if let Ok(mut queue) = save_status.lock() {
                queue.push((
                    StatusLevel::Success,
                    crate::localization::text("shell.diagram.saved"),
                ));
            }
            return;
        }
        match persist_diagram_with_timestamp(save_repo.as_ref(), diagram) {
            Ok(ts) => {
                save_flag.store(true, Ordering::SeqCst);
                if let Ok(mut cache) = save_cache.lock() {
                    cache.insert(diagram.id, (ts, diagram.entities.len()));
                }
                if let Ok(mut queue) = save_status.lock() {
                    queue.push((
                        StatusLevel::Success,
                        crate::localization::text("shell.diagram.saved"),
                    ));
                }
            }
            Err(err) => {
                tracing::warn!(%err, "failed to save diagram to local repository");
                if let Ok(mut queue) = save_status.lock() {
                    queue.push((
                        StatusLevel::Error,
                        crate::localization::format(
                            "shell.diagram.save_failed",
                            &[("error", &err.to_string())],
                        ),
                    ));
                }
            }
        }
    });

    #[cfg(not(target_arch = "wasm32"))]
    let export_sink = {
        let export_status = pending_status;
        Arc::new(move |artifact: ExportArtifact, cx: &mut gpui::App| {
            let name = format!(
                "{}{}",
                artifact.suggested_stem,
                export_suffix(artifact.format)
            );
            let answer =
                cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(&name));
            let export_status = export_status.clone();
            cx.spawn(async move |_| {
                let path = match answer.await {
                    Ok(Ok(Some(path))) => path,
                    Ok(Ok(None)) | Err(_) => return,
                    Ok(Err(error)) => {
                        if let Ok(mut queue) = export_status.lock() {
                            queue.push((StatusLevel::Error, error.to_string()));
                        }
                        return;
                    }
                };
                let status = match std::fs::write(&path, &artifact.bytes) {
                    Ok(()) => (
                        StatusLevel::Success,
                        crate::localization::format(
                            "shell.diagram.exported",
                            &[("path", &path.display().to_string())],
                        ),
                    ),
                    Err(err) => {
                        tracing::warn!(%err, path = %path.display(), "failed to write exported diagram");
                        (
                            StatusLevel::Error,
                            crate::localization::format(
                                "shell.diagram.export_failed",
                                &[("error", &err.to_string())],
                            ),
                        )
                    }
                };
                if let Ok(mut queue) = export_status.lock() {
                    queue.push(status);
                }
            })
        })
    };
    #[cfg(target_arch = "wasm32")]
    let export_sink = {
        let _ = pending_status;
        Arc::new(|_: ExportArtifact, _: &mut gpui::App| gpui::Task::ready(()))
    };

    #[cfg(not(target_arch = "wasm32"))]
    let import_source = Arc::new(|format: ImportFormat, cx: &mut gpui::App| {
        let answer = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |_| {
            let paths = match answer.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return Ok(None),
                Ok(Err(error)) => return Err(error.to_string()),
            };
            let Some(path) = paths.into_iter().next() else {
                return Ok(None);
            };
            let bytes = std::fs::read(&path).map_err(|err| err.to_string())?;
            let suggested_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("diagram.{}", format.extension()));
            Ok(Some(ImportPayload {
                bytes,
                suggested_name,
            }))
        })
    });
    #[cfg(target_arch = "wasm32")]
    let import_source = Arc::new(|_: ImportFormat, _: &mut gpui::App| gpui::Task::ready(Ok(None)));

    DiagramIoHooks {
        import_source: Some(import_source),
        export_sink: Some(export_sink),
        save_diagram: Some(save_diagram),
    }
}

/// Deterministically anonymizes schema, entity, column, constraint, index,
/// and custom type identifiers on a copy of `diagram` before preparing an
/// outbound AI conversion request.
pub fn anonymize_diagram_identifiers(diagram: &Diagram) -> Diagram {
    let mut copy = diagram.clone();
    for (idx, schema) in copy.schemas.values_mut().enumerate() {
        schema.name = format!("schema_{}", idx + 1);
    }
    for (e_idx, entity) in copy.entities.values_mut().enumerate() {
        entity.name = format!("entity_{}", e_idx + 1);
        for (c_idx, col_id) in entity.columns.iter().enumerate() {
            if let Some(col) = entity.column_data.get_mut(col_id) {
                col.name = format!("col_{}", c_idx + 1);
            }
        }
        for (k_idx, constraint) in entity.constraints.values_mut().enumerate() {
            if constraint.name.is_some() {
                constraint.name = Some(format!("cst_{}_{}", e_idx + 1, k_idx + 1));
            }
        }
        for (i_idx, index) in entity.indexes.values_mut().enumerate() {
            index.name = format!("idx_{}_{}", e_idx + 1, i_idx + 1);
        }
    }
    for (t_idx, ty) in copy.custom_types.values_mut().enumerate() {
        ty.name = format!("type_{}", t_idx + 1);
    }
    for (r_idx, rel) in copy.relationships.values_mut().enumerate() {
        if rel.constraint_name.is_some() {
            rel.constraint_name = Some(format!("fk_{}", r_idx + 1));
        }
    }
    copy
}

/// Formats a consented [`sqlly_diagram_io::ai_convert::AiConversionRequest`]
/// into a deterministic, human-auditable schema-only prompt string.
pub fn format_ai_conversion_prompt(
    diagram: &Diagram,
    target_dialect: Dialect,
    redaction: AiRedactionOptions,
    anonymize_identifiers: bool,
    user_consent: bool,
) -> Result<(String, String), sqlly_diagram_io::IoError> {
    let anonymized;
    let prepared = if anonymize_identifiers {
        anonymized = anonymize_diagram_identifiers(diagram);
        &anonymized
    } else {
        diagram
    };
    let req = build_ai_conversion_request(
        prepared,
        target_dialect,
        &AiConversionOptions {
            user_consent,
            redaction,
        },
    )?;
    let schema_json = serde_json::to_string_pretty(&req.schema_payload).unwrap_or_default();
    let mut prompt = String::new();
    prompt.push_str(&format!(
        "Convert this {} schema to idiomatic {} SQL DDL.\n\n",
        dialect_label(req.source_dialect),
        dialect_label(req.target_dialect),
    ));
    if !req.conversion_notes.is_empty() {
        prompt.push_str("Conversion notes:\n");
        for note in &req.conversion_notes {
            prompt.push_str("- ");
            prompt.push_str(note);
            prompt.push('\n');
        }
        prompt.push('\n');
    }
    prompt.push_str("Deterministic baseline DDL:\n```sql\n");
    prompt.push_str(&req.baseline_ddl);
    prompt.push_str("\n```\n\nSchema summary JSON:\n```json\n");
    prompt.push_str(&schema_json);
    prompt.push_str("\n```\n");
    Ok((prompt, req.baseline_ddl))
}

/// Strips optional markdown code fences returned by an LLM around SQL DDL.
fn strip_sql_code_fences(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map(|(_, body)| body).unwrap_or(rest);
        return after_lang
            .trim_end()
            .strip_suffix("```")
            .unwrap_or(after_lang)
            .trim()
            .to_owned();
    }
    trimmed.to_owned()
}

/// Opens a local [`Room`] + [`DiagramSession`] pair for `diagram` and completes
/// the initial handshake + snapshot delivery synchronously.
fn build_local_room_and_session(
    diagram: Diagram,
    actor_id: ActorId,
    now_ms: u64,
) -> (Room, SessionId, DiagramSession) {
    let diagram_id = diagram.id;
    let mut room = Room::with_engine(diagram, RoomConfig::default());
    let mut session = DiagramSession::new(
        actor_id,
        "Local",
        Box::new(sqlly_diagram_client::engine_api::Reducer),
        SessionConfig::default(),
    );
    let session_id = SessionId::new(Uuid::new_v4());
    let request = session.connect_request(diagram_id);
    if let Err(err) = room.open_session(
        SessionJoin {
            session_id,
            actor: actor_id,
            display_name: "Local".to_owned(),
            role: wire::SessionRole::Editor,
            request,
        },
        now_ms,
    ) {
        tracing::warn!(%err, "failed to open local Diagram Studio room session");
    }
    for output in room.take_outbox(session_id) {
        apply_room_output(&mut session, output, now_ms);
    }
    (room, session_id, session)
}

fn apply_room_output(
    session: &mut DiagramSession,
    output: RoomOutput,
    now_ms: u64,
) -> Vec<ClientEvent> {
    match output {
        RoomOutput::OpenRoom(response) => match session.open_room(response) {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!(%err, "diagram session open_room failed");
                Vec::new()
            }
        },
        RoomOutput::Snapshot(snapshot) => match session.apply_snapshot(&snapshot) {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!(%err, "diagram session apply_snapshot failed");
                Vec::new()
            }
        },
        RoomOutput::Envelope(envelope) => session.handle_server_envelope(&envelope, now_ms),
    }
}

struct LibraryEntry {
    summary: DiagramSummary,
    entity_count: usize,
}

struct LibraryModalState {
    entries: Vec<LibraryEntry>,
    backups: Vec<BackupInfo>,
    new_dialect: Dialect,
    new_name_input: Entity<InputState>,
    renaming_id: Option<DiagramId>,
    rename_input: Entity<InputState>,
    confirm_delete_id: Option<DiagramId>,
    backups_for_id: Option<DiagramId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AiPromptCacheKey {
    optimistic_generation: u64,
    target_dialect: Dialect,
    redact_comments: bool,
    redact_defaults: bool,
    redact_definitions: bool,
    anonymize_identifiers: bool,
    user_consent: bool,
}

struct AiConvertModalState {
    target_dialect: Dialect,
    redaction: AiRedactionOptions,
    anonymize_identifiers: bool,
    user_consent: bool,
    running_ai: bool,
    ddl_input: Entity<TextareaState>,
    ddl_text: String,
    proposal: Option<AiConversionProposal>,
    cached_key: Option<AiPromptCacheKey>,
    /// Cached `(full_prompt, baseline_ddl, preview_slice)` so render frames
    /// and typing never re-clone the diagram, re-emit DDL, or re-serialize JSON.
    cached_prompt: Option<(String, String, SharedString)>,
    _ddl_sub: Subscription,
}

// One dialog at a time.
#[allow(clippy::large_enum_variant)]
enum HostModal {
    Library(LibraryModalState),
    AiConvert(AiConvertModalState),
}

/// GPUI workbench host view for a Diagram Studio tab.
pub struct DiagramStudioHost {
    session: Entity<DiagramSession>,
    studio: Entity<DiagramStudioView>,
    canvas: Entity<DiagramCanvas>,
    room: Room,
    session_id: SessionId,
    actor_id: ActorId,
    repo: Arc<dyn DiagramRepository>,
    epoch: Instant,
    saved: Arc<AtomicBool>,
    pending_status: PendingStatusSlot,
    /// Cache of `(updated_at_millis, entity_count)` per stored diagram so
    /// library refreshes avoid N+1 full protobuf snapshot decodes.
    entity_count_cache: EntityCountCache,
    source_binding: Option<LiveSourceBinding>,
    /// The database as this diagram last saw it, under the diagram's ids.
    #[cfg(not(target_arch = "wasm32"))]
    base: Option<Diagram>,
    /// `base` has something the stored diagram may not have; see `learn_base`.
    #[cfg(not(target_arch = "wasm32"))]
    base_unsaved: bool,
    /// The open comparison with the database.
    #[cfg(not(target_arch = "wasm32"))]
    compare: Option<sync::ComparePanel>,
    /// What this diagram is reading from the database. Closing the diagram
    /// ends it, and so does asking for something else.
    #[cfg(not(target_arch = "wasm32"))]
    reading: Option<crate::workbench::kit::CancelOnDrop>,
    active_modal: Option<HostModal>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DiagramHostEvent> for DiagramStudioHost {}

impl DiagramStudioHost {
    #[cfg(test)]
    pub(super) fn entity_names(&self, cx: &App) -> Vec<String> {
        let session = self.session.read(cx);
        let document = session.optimistic();
        document
            .entities
            .values()
            .map(|e| e.name.to_string())
            .collect()
    }

    /// Creates a new blank Diagram Studio tab for `dialect`.
    pub fn new_blank(
        name: impl Into<String>,
        dialect: Dialect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let diagram = build_blank_diagram(name, dialect);
        Self::open_diagram(diagram, window, cx)
    }

    /// Opens an existing (or freshly materialized) [`Diagram`] inside a new
    /// local room session.
    pub fn open_diagram(diagram: Diagram, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let epoch = Instant::now();
        let actor_id = ActorId::new(Uuid::new_v4());
        let repo = open_repository();
        let saved = Arc::new(AtomicBool::new(false));
        let pending_status: PendingStatusSlot = Arc::new(Mutex::new(Vec::new()));
        let entity_count_cache: EntityCountCache = Arc::new(Mutex::new(HashMap::new()));
        let inferred_binding = infer_source_binding(repo.as_ref(), &diagram);
        #[cfg(not(target_arch = "wasm32"))]
        let diagram_id = diagram.id;

        let should_fit = !diagram.entities.is_empty();
        let (room, session_id, initial_session) =
            build_local_room_and_session(diagram, actor_id, 0);

        let session = cx.new(|_| initial_session);
        let canvas = cx.new(|cx| {
            let mut canvas = DiagramCanvas::new(session.clone(), window, cx);
            if should_fit {
                canvas.schedule_fit_to_content(cx);
            }
            canvas
        });
        let clock: Clock =
            Arc::new(move || u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX));
        let io_hooks = build_io_hooks(
            repo.clone(),
            saved.clone(),
            pending_status.clone(),
            entity_count_cache.clone(),
        );
        let studio = cx.new(|cx| {
            DiagramStudioView::new(
                session.clone(),
                Some(canvas.clone().into()),
                clock,
                io_hooks,
                window,
                cx,
            )
        });

        let mut host = Self {
            session,
            studio,
            canvas,
            room,
            session_id,
            actor_id,
            repo,
            epoch,
            saved,
            pending_status,
            entity_count_cache,
            source_binding: inferred_binding,
            #[cfg(not(target_arch = "wasm32"))]
            base: None,
            #[cfg(not(target_arch = "wasm32"))]
            base_unsaved: false,
            #[cfg(not(target_arch = "wasm32"))]
            compare: None,
            #[cfg(not(target_arch = "wasm32"))]
            reading: None,
            active_modal: None,
            _subscriptions: Vec::new(),
        };
        #[cfg(not(target_arch = "wasm32"))]
        host.recall_base(diagram_id);
        host.edited();
        host.install_subscriptions(window, cx);
        host
    }

    /// Replaces the currently hosted diagram (for example after an import or
    /// opening a diagram from the library).
    pub fn replace_diagram(
        &mut self,
        diagram: Diagram,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let inferred = infer_source_binding(self.repo.as_ref(), &diagram);
        self.replace_diagram_with_source(diagram, inferred, None, window, cx);
    }

    /// Replaces the currently hosted diagram along with optional live-source
    /// refresh binding and baseline introspection snapshot.
    pub fn replace_diagram_with_source(
        &mut self,
        diagram: Diagram,
        source_binding: Option<LiveSourceBinding>,
        baseline_import: Option<ImportResult>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // What is on its way from the database is about the diagram that goes.
        // The same diagram with changes in it keeps waiting.
        #[cfg(not(target_arch = "wasm32"))]
        if self.session.read(cx).optimistic().id != diagram.id {
            self.reading = None;
        }
        let now_ms = self.now_ms();
        let new_title = diagram.name.clone();
        if let Some(ref binding) = source_binding {
            save_source_binding_mapping(self.repo.as_ref(), &diagram, binding);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let (diagram_id, imported) = (diagram.id, baseline_import.map(|_| diagram.clone()));
        #[cfg(target_arch = "wasm32")]
        let _ = baseline_import;
        let should_fit = !diagram.entities.is_empty();
        let (room, session_id, fresh_session) =
            build_local_room_and_session(diagram, self.actor_id, now_ms);
        self.room = room;
        self.session_id = session_id;
        self.source_binding = source_binding;
        // A fresh import is by definition what the database looks like.
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.compare = None;
            match imported {
                Some(imported) => self.set_base(imported),
                None => self.recall_base(diagram_id),
            }
        }
        self.edited();
        self.active_modal = None;

        let session = cx.new(|_| fresh_session);
        let canvas = cx.new(|cx| {
            let mut canvas = DiagramCanvas::new(session.clone(), window, cx);
            if should_fit {
                canvas.schedule_fit_to_content(cx);
            }
            canvas
        });
        let epoch = self.epoch;
        let clock: Clock =
            Arc::new(move || u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX));
        let io_hooks = build_io_hooks(
            self.repo.clone(),
            self.saved.clone(),
            self.pending_status.clone(),
            self.entity_count_cache.clone(),
        );
        let studio = cx.new(|cx| {
            DiagramStudioView::new(
                session.clone(),
                Some(canvas.clone().into()),
                clock,
                io_hooks,
                window,
                cx,
            )
        });

        self.session = session;
        self.canvas = canvas.clone();
        self.studio = studio;
        self.install_subscriptions(window, cx);

        canvas.update(cx, |canvas, cx| {
            canvas.fit_to_content(cx);
            cx.notify();
        });
        if !new_title.is_empty() {
            cx.emit(DiagramHostEvent::TitleChanged(new_title));
        }
        cx.notify();
    }

    /// The diagram differs from the stored one. The next save writes the base
    /// too: another tab may have stored a newer one with its own design.
    fn edited(&mut self) {
        self.saved.store(false, Ordering::SeqCst);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.base_unsaved = true;
        }
    }

    /// The diagram is what is stored, and so is its base.
    fn mark_saved(&mut self) {
        self.saved.store(true, Ordering::SeqCst);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.base_unsaved = false;
        }
    }

    /// Loads what this diagram last saw of its database, and which part of it
    /// the import was limited to.
    #[cfg(not(target_arch = "wasm32"))]
    fn recall_base(&mut self, id: DiagramId) {
        self.base = None;
        let Some(saved) = sync::load_baseline(id) else {
            return;
        };
        if let Some(binding) = &mut self.source_binding
            && binding.schema_filter.is_none()
            && binding.table_filter.is_none()
        {
            binding.schema_filter = saved.schema_filter;
            binding.table_filter = saved.table_filter;
        }
        self.base = saved.diagram;
    }

    /// `binding` limited to the part of the database the import was limited
    /// to, which a binding worked out from the diagram alone does not know.
    #[cfg(not(target_arch = "wasm32"))]
    fn with_saved_scope(
        &self,
        mut binding: LiveSourceBinding,
        cx: &Context<Self>,
    ) -> LiveSourceBinding {
        if binding.schema_filter.is_none()
            && binding.table_filter.is_none()
            && let Some(saved) = sync::load_baseline(self.session.read(cx).optimistic().id)
        {
            binding.schema_filter = saved.schema_filter;
            binding.table_filter = saved.table_filter;
        }
        binding
    }

    /// Runs after anything the diagram may have changed in.
    fn after_activity(&mut self, cx: &mut Context<Self>) {
        self.pump(cx);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let id = self.session.read(cx).optimistic().id;
            self.store_learned_base(id);
            self.follow_edits(cx);
        }
    }

    /// Opens the Diagram Library modal showing saved diagrams, blank creation,
    /// rename/duplicate/delete actions, and rolling snapshot backups.
    pub fn open_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current_dialect = self.session.read(cx).optimistic().dialect;
        let new_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::text(
                "diagram_studio.host.library.new_name_placeholder",
            ))
        });
        let rename_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::text(
                "diagram_studio.host.library.rename_placeholder",
            ))
        });
        let (entries, backups) = self.load_library_snapshot(cx);
        self.active_modal = Some(HostModal::Library(LibraryModalState {
            entries,
            backups,
            new_dialect: current_dialect,
            new_name_input,
            renaming_id: None,
            rename_input,
            confirm_delete_id: None,
            backups_for_id: None,
        }));
        cx.notify();
    }

    /// Delivers the result of an explicit user-triggered AI DDL conversion run.
    pub fn receive_ai_ddl_result(
        &mut self,
        result: Result<String, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(HostModal::AiConvert(ref mut state)) = self.active_modal else {
            return;
        };
        state.running_ai = false;
        if let Ok(raw_sql) = result {
            let cleaned = strip_sql_code_fences(&raw_sql);
            state.ddl_text = cleaned.clone();
            state.proposal = Some(validate_ai_conversion_response(
                &cleaned,
                state.target_dialect,
            ));
            let input = state.ddl_input.clone();
            input.update(cx, |ta, cx| {
                ta.set_value(cleaned, window, cx);
            });
        }
        cx.notify();
    }

    /// Clears the in-flight spinner when no AI provider is configured.
    pub fn receive_ai_unavailable(&mut self, cx: &mut Context<Self>) {
        if let Some(HostModal::AiConvert(ref mut state)) = self.active_modal {
            state.running_ai = false;
            cx.notify();
        }
    }

    /// Whether the current diagram state has been saved to the local
    /// repository since the last committed edit.
    #[allow(dead_code)]
    #[must_use]
    pub fn is_saved(&self) -> bool {
        self.saved.load(Ordering::SeqCst)
    }

    /// The current diagram's name.
    #[allow(dead_code)]
    #[must_use]
    pub fn diagram_name(&self, cx: &App) -> String {
        self.session.read(cx).optimistic().name.clone()
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn load_library_snapshot(&self, cx: &App) -> (Vec<LibraryEntry>, Vec<BackupInfo>) {
        let (current_id, current_entity_count) = {
            let doc = self.session.read(cx).optimistic();
            (doc.id, doc.entities.len())
        };
        let mut summaries = self.repo.list().unwrap_or_default();
        summaries.sort_by_key(|a| std::cmp::Reverse(a.updated_at_millis));
        let mut cache_guard = self.entity_count_cache.lock().ok();
        let live_ids: BTreeSet<DiagramId> = summaries.iter().map(|s| s.id).collect();
        if let Some(cache) = cache_guard.as_deref_mut() {
            cache.retain(|id, _| live_ids.contains(id));
        }
        let entries = summaries
            .into_iter()
            .map(|summary| {
                let entity_count = if summary.id == current_id {
                    if let Some(cache) = cache_guard.as_deref_mut() {
                        cache.insert(
                            summary.id,
                            (summary.updated_at_millis, current_entity_count),
                        );
                    }
                    current_entity_count
                } else if let Some(cached) = cache_guard
                    .as_deref()
                    .and_then(|c| c.get(&summary.id))
                    .filter(|(ts, _)| *ts == summary.updated_at_millis)
                    .map(|(_, count)| *count)
                {
                    cached
                } else {
                    let count = self
                        .repo
                        .load_snapshot(summary.id)
                        .map(|snap| snap.document.entities.len())
                        .unwrap_or(0);
                    if let Some(cache) = cache_guard.as_deref_mut() {
                        cache.insert(summary.id, (summary.updated_at_millis, count));
                    }
                    count
                };
                LibraryEntry {
                    summary,
                    entity_count,
                }
            })
            .collect();
        drop(cache_guard);
        let backups = self.repo.backups().unwrap_or_default();
        (entries, backups)
    }

    fn refresh_library_modal(&mut self, cx: &App) {
        let (entries, backups) = self.load_library_snapshot(cx);
        if let Some(HostModal::Library(ref mut state)) = self.active_modal {
            state.entries = entries;
            state.backups = backups;
        }
    }

    fn request_live_refresh(&mut self, cx: &mut Context<Self>) {
        let binding = self.source_binding.clone().or_else(|| {
            let diagram = self.session.read(cx).optimistic();
            infer_source_binding(self.repo.as_ref(), diagram)
        });
        #[cfg(not(target_arch = "wasm32"))]
        let binding = binding.map(|binding| self.with_saved_scope(binding, cx));
        match binding {
            Some(binding) => {
                self.source_binding = Some(binding.clone());
                cx.emit(DiagramHostEvent::RefreshRequested(binding));
            }
            None => {
                cx.emit(DiagramHostEvent::Status {
                    level: StatusLevel::Warning,
                    message: crate::localization::text("shell.diagram.refresh_no_source"),
                });
            }
        }
    }

    fn open_ai_convert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current_dialect = self.session.read(cx).optimistic().dialect;
        let target_dialect = if current_dialect == Dialect::Postgres {
            Dialect::SqlServer
        } else {
            Dialect::Postgres
        };
        let ddl_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder(crate::localization::text(
                "diagram_studio.host.ai_convert.ddl_placeholder",
            ))
        });
        let watch = ddl_input.clone();
        let ddl_sub = cx.subscribe_in(
            &ddl_input,
            window,
            move |this, _state, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let next_text = watch.read(cx).value().to_string();
                    if let Some(HostModal::AiConvert(ref mut state)) = this.active_modal {
                        state.ddl_text = next_text.clone();
                        state.proposal = if next_text.trim().is_empty() {
                            None
                        } else {
                            Some(validate_ai_conversion_response(
                                &next_text,
                                state.target_dialect,
                            ))
                        };
                        cx.notify();
                    }
                }
            },
        );
        self.active_modal = Some(HostModal::AiConvert(AiConvertModalState {
            target_dialect,
            redaction: AiRedactionOptions::default(),
            anonymize_identifiers: false,
            user_consent: false,
            running_ai: false,
            ddl_input,
            ddl_text: String::new(),
            proposal: None,
            cached_key: None,
            cached_prompt: None,
            _ddl_sub: ddl_sub,
        }));
        cx.notify();
    }

    fn install_subscriptions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._subscriptions.clear();

        let sub_studio_events = cx.subscribe_in(
            &self.studio,
            window,
            |this, _studio, event: &StudioEvent, window, cx| {
                this.drain_pending_status(cx);
                match event {
                    StudioEvent::ImportOpened(diagram) => {
                        // A file from elsewhere has its own history with the
                        // database, which this machine knows nothing about.
                        #[cfg(not(target_arch = "wasm32"))]
                        sync::forget_database(diagram.id);
                        this.replace_diagram((**diagram).clone(), window, cx);
                    }
                    StudioEvent::CopySmartQuery(sql) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(sql.clone()));
                        cx.emit(DiagramHostEvent::Status {
                            level: StatusLevel::Success,
                            message: crate::localization::text("shell.diagram.smart_query_copied"),
                        });
                    }
                    StudioEvent::LibraryRequested => {
                        this.open_library(window, cx);
                    }
                    StudioEvent::RefreshRequested => {
                        this.request_live_refresh(cx);
                    }
                    StudioEvent::AiConvertRequested => {
                        this.open_ai_convert(window, cx);
                    }
                    StudioEvent::FitRequested
                    | StudioEvent::RelationshipModeChanged(_)
                    | StudioEvent::ExportProduced(_) => {}
                }
            },
        );
        let obs_studio = cx.observe(&self.studio, |this, _studio, cx| {
            this.after_activity(cx);
            this.drain_pending_status(cx);
        });
        let obs_canvas = cx.observe(&self.canvas, |this, _canvas, cx| {
            this.after_activity(cx);
        });
        let obs_session = cx.observe(&self.session, |this, _session, cx| {
            this.after_activity(cx);
        });

        self._subscriptions
            .extend([sub_studio_events, obs_studio, obs_canvas, obs_session]);
    }

    fn drain_pending_status(&mut self, cx: &mut Context<Self>) {
        let drained: Vec<(StatusLevel, String)> = self
            .pending_status
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for (level, message) in drained {
            cx.emit(DiagramHostEvent::Status { level, message });
        }
    }

    /// Pumps any queued client envelopes through the local authoritative room
    /// and delivers resulting commits/rejections back to the session and
    /// studio view.
    fn pump(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).outgoing_len() == 0 {
            return;
        }
        let now_ms = self.now_ms();
        let outgoing = self
            .session
            .update(cx, |session, _| session.take_outgoing());
        if outgoing.is_empty() {
            return;
        }
        for envelope in outgoing {
            if let Err(err) = self
                .room
                .handle_envelope(self.session_id, &envelope, now_ms)
            {
                tracing::warn!(%err, "local diagram room rejected envelope");
            }
        }
        let outputs = self.room.take_outbox(self.session_id);
        if outputs.is_empty() {
            return;
        }
        let mut all_events = Vec::new();
        self.session.update(cx, |session, _| {
            for output in outputs {
                all_events.extend(apply_room_output(session, output, now_ms));
            }
        });
        if all_events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::BatchCommitted { .. }))
        {
            self.edited();
        }
        if !all_events.is_empty() {
            self.studio.update(cx, |studio, cx| {
                studio.pump(all_events, cx);
            });
            self.canvas.update(cx, |_, cx| cx.notify());
        }
    }

    fn persist_diagram_cached(&self, diagram: &Diagram) -> Result<(), StorageError> {
        let ts = persist_diagram_with_timestamp(self.repo.as_ref(), diagram)?;
        if let Ok(mut cache) = self.entity_count_cache.lock() {
            cache.insert(diagram.id, (ts, diagram.entities.len()));
        }
        Ok(())
    }

    fn create_backup_for_diagram(&mut self, id: DiagramId, cx: &mut Context<Self>) {
        let current_doc = self.session.read(cx).optimistic().clone();
        let target_doc = if current_doc.id == id {
            Ok(current_doc)
        } else {
            self.repo.open(id).map(|opened| opened.document)
        };
        match target_doc.and_then(|doc| self.repo.snapshot_now(id, &doc)) {
            Ok(_) => {
                self.refresh_library_modal(cx);
                cx.emit(DiagramHostEvent::Status {
                    level: StatusLevel::Success,
                    message: crate::localization::text("shell.diagram.library_backup_created"),
                });
            }
            Err(err) => {
                cx.emit(DiagramHostEvent::Status {
                    level: StatusLevel::Error,
                    message: crate::localization::format(
                        "shell.diagram.library_backup_failed",
                        &[("error", &err.to_string())],
                    ),
                });
            }
        }
        cx.notify();
    }

    fn restore_diagram_from_backup(
        &mut self,
        diagram_id: DiagramId,
        backup: &BackupInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let restored: Result<Diagram, String> = {
            #[cfg(not(target_arch = "wasm32"))]
            {
                if let Some(ref path) = backup.path {
                    let clock: Arc<dyn sqlly_diagram_storage::Clock> = Arc::new(SystemClock);
                    SqliteRepository::open(path, clock)
                        .and_then(|backup_repo| backup_repo.open(diagram_id))
                        .map(|opened| opened.document)
                        .map_err(|err| err.to_string())
                } else {
                    self.repo
                        .open(diagram_id)
                        .map(|opened| opened.document)
                        .map_err(|err| err.to_string())
                }
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = backup;
                self.repo
                    .open(diagram_id)
                    .map(|opened| opened.document)
                    .map_err(|err| err.to_string())
            }
        };

        match restored {
            Ok(doc) => {
                let name = doc.name.clone();
                if let Err(err) = self.persist_diagram_cached(&doc) {
                    cx.emit(DiagramHostEvent::Status {
                        level: StatusLevel::Error,
                        message: crate::localization::format(
                            "shell.diagram.library_restore_failed",
                            &[("error", &err.to_string())],
                        ),
                    });
                    return;
                }
                #[cfg(not(target_arch = "wasm32"))]
                sync::forget_database(doc.id);
                self.replace_diagram(doc, window, cx);
                self.mark_saved();
                cx.emit(DiagramHostEvent::Status {
                    level: StatusLevel::Success,
                    message: crate::localization::format(
                        "shell.diagram.library_backup_restored",
                        &[("name", &name)],
                    ),
                });
            }
            Err(err) => {
                cx.emit(DiagramHostEvent::Status {
                    level: StatusLevel::Error,
                    message: crate::localization::format(
                        "shell.diagram.library_restore_failed",
                        &[("error", &err)],
                    ),
                });
            }
        }
    }

    fn ensure_ai_convert_prompt_cached(&mut self, cx: &Context<Self>) {
        let Some(HostModal::AiConvert(ref mut state)) = self.active_modal else {
            return;
        };
        let key = AiPromptCacheKey {
            optimistic_generation: self.session.read(cx).optimistic_generation(),
            target_dialect: state.target_dialect,
            redact_comments: state.redaction.redact_comments,
            redact_defaults: state.redaction.redact_defaults,
            redact_definitions: state.redaction.redact_definitions,
            anonymize_identifiers: state.anonymize_identifiers,
            user_consent: state.user_consent,
        };
        if state.cached_key == Some(key) {
            return;
        }
        state.cached_key = Some(key);
        if !state.user_consent {
            state.cached_prompt = None;
            return;
        }
        let diagram = self.session.read(cx).optimistic();
        state.cached_prompt = format_ai_conversion_prompt(
            diagram,
            state.target_dialect,
            state.redaction,
            state.anonymize_identifiers,
            true,
        )
        .ok()
        .map(|(prompt, baseline)| {
            let preview_slice: String = prompt.chars().take(1200).collect();
            (prompt, baseline, SharedString::from(preview_slice))
        });
    }

    fn render_modal_overlay(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if matches!(self.active_modal, Some(HostModal::AiConvert(_))) {
            self.ensure_ai_convert_prompt_cached(cx);
        }
        let modal = self.active_modal.as_ref()?;
        let card = match modal {
            HostModal::Library(state) => self.render_library_modal(state, cx),
            HostModal::AiConvert(state) => self.render_ai_convert_modal(state, cx),
        };
        let backdrop = gpui::black().opacity(0.45);
        Some(
            div()
                .id("diagram-host-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(backdrop)
                .flex()
                .items_center()
                .justify_center()
                .p(px(24.0))
                .on_mouse_down(gpui::MouseButton::Left, |_: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                })
                .child(card)
                .into_any_element(),
        )
    }

    fn render_library_modal(
        &self,
        state: &LibraryModalState,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme();
        let bg = theme.popover;
        let border = theme.border;
        let muted = theme.muted_foreground;
        let fg = theme.foreground;
        let secondary_bg = theme.secondary;

        let new_name_input = state.new_name_input.clone();
        let selected_dialect = state.new_dialect;

        let mut dialect_row = div().flex().flex_wrap().gap(px(6.0));
        for dialect in ALL_DIALECTS {
            let active = dialect == selected_dialect;
            let btn = Button::new(("diagram-lib-dialect", dialect as usize))
                .xsmall()
                .label(dialect_label(dialect))
                .when(active, |b| b.primary())
                .when(!active, |b| b.outline())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(HostModal::Library(ref mut s)) = this.active_modal {
                        s.new_dialect = dialect;
                        cx.notify();
                    }
                }));
            dialect_row = dialect_row.child(btn);
        }

        let mut list = div()
            .id("diagram-lib-list")
            .flex()
            .flex_col()
            .gap(px(8.0))
            .max_h(px(360.0))
            .overflow_y_scroll();

        if state.entries.is_empty() {
            list = list.child(
                div()
                    .p(px(14.0))
                    .rounded(px(6.0))
                    .bg(secondary_bg)
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child(crate::localization::text(
                        "diagram_studio.host.library.empty",
                    )),
            );
        } else {
            for entry in &state.entries {
                let id = entry.summary.id;
                let name = entry.summary.name.clone();
                let dialect = entry.summary.dialect;
                let entity_count_str = entry.entity_count.to_string();
                let is_renaming = state.renaming_id == Some(id);
                let is_confirming_delete = state.confirm_delete_id == Some(id);
                let is_showing_backups = state.backups_for_id == Some(id);

                let mut row = div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(border)
                    .bg(secondary_bg);

                if is_renaming {
                    let rename_input = state.rename_input.clone();
                    let rename_input_save = rename_input.clone();
                    row = row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().flex_1().child(Input::new(&rename_input).small()))
                            .child(
                                Button::new((
                                    "diagram-lib-rename-save",
                                    id.as_uuid().as_u128() as u64,
                                ))
                                .xsmall()
                                .primary()
                                .label(crate::localization::text(
                                    "diagram_studio.host.library.rename_save",
                                ))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        let next_name =
                                            rename_input_save.read(cx).value().trim().to_owned();
                                        if next_name.is_empty() {
                                            return;
                                        }
                                        match this.repo.rename(id, &next_name) {
                                            Ok(renamed) => {
                                                if let Ok(mut cache) =
                                                    this.entity_count_cache.lock()
                                                    && let Some(&(_, count)) = cache.get(&id)
                                                {
                                                    cache.insert(
                                                        id,
                                                        (renamed.updated_at_millis, count),
                                                    );
                                                }
                                                if this.session.read(cx).optimistic().id == id {
                                                    cx.emit(DiagramHostEvent::TitleChanged(
                                                        next_name.clone(),
                                                    ));
                                                }
                                                if let Some(HostModal::Library(ref mut s)) =
                                                    this.active_modal
                                                {
                                                    s.renaming_id = None;
                                                }
                                                this.refresh_library_modal(cx);
                                                cx.emit(DiagramHostEvent::Status {
                                                    level: StatusLevel::Success,
                                                    message: crate::localization::format(
                                                        "shell.diagram.library_renamed",
                                                        &[("name", &next_name)],
                                                    ),
                                                });
                                            }
                                            Err(err) => {
                                                cx.emit(DiagramHostEvent::Status {
                                                    level: StatusLevel::Error,
                                                    message: crate::localization::format(
                                                        "shell.diagram.library_rename_failed",
                                                        &[("error", &err.to_string())],
                                                    ),
                                                });
                                            }
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new((
                                    "diagram-lib-rename-cancel",
                                    id.as_uuid().as_u128() as u64,
                                ))
                                .xsmall()
                                .outline()
                                .label(crate::localization::text(
                                    "diagram_studio.host.library.rename_cancel",
                                ))
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if let Some(HostModal::Library(ref mut s)) =
                                            this.active_modal
                                        {
                                            s.renaming_id = None;
                                            cx.notify();
                                        }
                                    },
                                )),
                            ),
                    );
                } else {
                    let name_for_open = name.clone();
                    let name_for_rename = name.clone();
                    let name_for_dup = name.clone();
                    let rename_input_handle = state.rename_input.clone();
                    let row_key = id.as_uuid().as_u128() as u64;

                    row = row.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(fg)
                                            .child(SharedString::from(name.clone())),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(muted)
                                            .child(SharedString::from(format!(
                                                "{} · {}",
                                                dialect_label(dialect),
                                                crate::localization::format(
                                                    "diagram_studio.host.library.entity_count",
                                                    &[("count", &entity_count_str)],
                                                )
                                            ))),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(
                                        Button::new(("diagram-lib-open", row_key))
                                            .xsmall()
                                            .primary()
                                            .label(crate::localization::text("diagram_studio.host.library.open_button"))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                match this.repo.open(id) {
                                                    Ok(opened) => {
                                                        this.replace_diagram(
                                                            opened.document,
                                                            window,
                                                            cx,
                                                        );
                                                        this.mark_saved();
                                                        cx.emit(DiagramHostEvent::Status {
                                                            level: StatusLevel::Success,
                                                            message: crate::localization::format(
                                                                "shell.diagram.library_opened",
                                                                &[("name", &name_for_open)],
                                                            ),
                                                        });
                                                    }
                                                    Err(err) => {
                                                        cx.emit(DiagramHostEvent::Status {
                                                            level: StatusLevel::Error,
                                                            message: crate::localization::format(
                                                                "shell.diagram.library_open_failed",
                                                                &[("error", &err.to_string())],
                                                            ),
                                                        });
                                                    }
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new(("diagram-lib-rename", row_key))
                                            .xsmall()
                                            .outline()
                                            .label(crate::localization::text("diagram_studio.host.library.rename_button"))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                rename_input_handle.update(cx, |inp, cx| {
                                                    inp.set_value(
                                                        name_for_rename.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                                if let Some(HostModal::Library(ref mut s)) =
                                                    this.active_modal
                                                {
                                                    s.renaming_id = Some(id);
                                                    s.confirm_delete_id = None;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new(("diagram-lib-dup", row_key))
                                            .xsmall()
                                            .outline()
                                            .label(crate::localization::text("diagram_studio.host.library.duplicate_button"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let copy_name = crate::localization::format(
                                                    "diagram_studio.host.library.duplicate_name_template",
                                                    &[("name", &name_for_dup)],
                                                );
                                                let new_id = DiagramId::new(Uuid::new_v4());
                                                match this.repo.clone_diagram_with_id(
                                                    id,
                                                    new_id,
                                                    &copy_name,
                                                    true,
                                                ) {
                                                    Ok(cloned) => {
                                                        if let Ok(mut cache) =
                                                            this.entity_count_cache.lock()
                                                            && let Some(&(_, count)) = cache.get(&id)
                                                        {
                                                            cache.insert(
                                                                new_id,
                                                                (cloned.updated_at_millis, count),
                                                            );
                                                        }
                                                        this.refresh_library_modal(cx);
                                                        cx.emit(DiagramHostEvent::Status {
                                                            level: StatusLevel::Success,
                                                            message: crate::localization::format(
                                                                "shell.diagram.library_duplicated",
                                                                &[("name", &copy_name)],
                                                            ),
                                                        });
                                                    }
                                                    Err(err) => {
                                                        cx.emit(DiagramHostEvent::Status {
                                                            level: StatusLevel::Error,
                                                            message: crate::localization::format(
                                                                "shell.diagram.library_duplicate_failed",
                                                                &[("error", &err.to_string())],
                                                            ),
                                                        });
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(("diagram-lib-backups", row_key))
                                            .xsmall()
                                            .outline()
                                            .label(crate::localization::text("diagram_studio.host.library.backups_button"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(HostModal::Library(ref mut s)) =
                                                    this.active_modal
                                                {
                                                    s.backups_for_id = if s.backups_for_id == Some(id)
                                                    {
                                                        None
                                                    } else {
                                                        Some(id)
                                                    };
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new(("diagram-lib-del", row_key))
                                            .xsmall()
                                            .outline()
                                            .label(crate::localization::text("diagram_studio.host.library.delete_button"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(HostModal::Library(ref mut s)) =
                                                    this.active_modal
                                                {
                                                    s.confirm_delete_id = Some(id);
                                                    s.renaming_id = None;
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            ),
                    );
                }

                if is_confirming_delete {
                    let name_for_del = name.clone();
                    let del_key = id.as_uuid().as_u128() as u64;
                    row = row.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .pt(px(4.0))
                            .border_t_1()
                            .border_color(border)
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.danger)
                                    .child(crate::localization::format(
                                        "diagram_studio.host.library.delete_confirm_prompt",
                                        &[("name", &name)],
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        Button::new(("diagram-lib-del-cancel", del_key))
                                            .xsmall()
                                            .outline()
                                            .label(crate::localization::text("diagram_studio.host.library.delete_confirm_cancel"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(HostModal::Library(ref mut s)) =
                                                    this.active_modal
                                                {
                                                    s.confirm_delete_id = None;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new(("diagram-lib-del-yes", del_key))
                                            .xsmall()
                                            .danger()
                                            .label(crate::localization::text("diagram_studio.host.library.delete_confirm_yes"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                match this.repo.delete(id) {
                                                    Ok(()) => {
                                                        #[cfg(not(target_arch = "wasm32"))]
                                                        sync::forget(id);
                                                        if let Ok(mut cache) =
                                                            this.entity_count_cache.lock()
                                                        {
                                                            cache.remove(&id);
                                                        }
                                                        if let Some(HostModal::Library(ref mut s)) =
                                                            this.active_modal
                                                        {
                                                            s.confirm_delete_id = None;
                                                        }
                                                        this.refresh_library_modal(cx);
                                                        cx.emit(DiagramHostEvent::Status {
                                                            level: StatusLevel::Success,
                                                            message: crate::localization::format(
                                                                "shell.diagram.library_deleted",
                                                                &[("name", &name_for_del)],
                                                            ),
                                                        });
                                                    }
                                                    Err(err) => {
                                                        cx.emit(DiagramHostEvent::Status {
                                                            level: StatusLevel::Error,
                                                            message: crate::localization::format(
                                                                "shell.diagram.library_delete_failed",
                                                                &[("error", &err.to_string())],
                                                            ),
                                                        });
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    );
                }

                if is_showing_backups {
                    let b_key = id.as_uuid().as_u128() as u64;
                    let mut drawer = div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .pt(px(6.0))
                        .border_t_1()
                        .border_color(border)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(div().text_size(px(12.0)).text_color(fg).child(
                                    crate::localization::text(
                                        "diagram_studio.host.library.backups_title",
                                    ),
                                ))
                                .child(
                                    Button::new(("diagram-lib-backup-create", b_key))
                                        .xsmall()
                                        .outline()
                                        .label(crate::localization::text(
                                            "diagram_studio.host.library.backups_create_button",
                                        ))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.create_backup_for_diagram(id, cx);
                                        })),
                                ),
                        );

                    if state.backups.is_empty() {
                        drawer = drawer.child(div().text_size(px(11.0)).text_color(muted).child(
                            crate::localization::text("diagram_studio.host.library.backups_empty"),
                        ));
                    } else {
                        for backup in &state.backups {
                            let backup_clone = backup.clone();
                            let seq_str = backup.seq.to_string();
                            drawer = drawer.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(div().text_size(px(11.0)).text_color(muted).child(
                                        crate::localization::format(
                                            "diagram_studio.host.library.backups_slot_label",
                                            &[("seq", &seq_str)],
                                        ),
                                    ))
                                    .child(
                                        Button::new((
                                            "diagram-lib-backup-restore",
                                            b_key.wrapping_add(u64::from(backup.seq)),
                                        ))
                                        .xsmall()
                                        .outline()
                                        .label(crate::localization::text(
                                            "diagram_studio.host.library.backups_restore_button",
                                        ))
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.restore_diagram_from_backup(
                                                    id,
                                                    &backup_clone,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    ),
                            );
                        }
                    }
                    row = row.child(drawer);
                }

                list = list.child(row);
            }
        }

        let create_name_input = new_name_input.clone();
        div()
            .w(px(680.0))
            .max_w(px(740.0))
            .rounded(px(10.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(16.0)).text_color(fg).child(
                                crate::localization::text("diagram_studio.host.library.title"),
                            ))
                            .child(div().text_size(px(12.0)).text_color(muted).child(
                                crate::localization::text("diagram_studio.host.library.subtitle"),
                            )),
                    )
                    .child(
                        Button::new("diagram-lib-close")
                            .xsmall()
                            .outline()
                            .label(crate::localization::text(
                                "diagram_studio.host.library.close",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(border)
                    .child(div().text_size(px(12.0)).text_color(fg).child(
                        crate::localization::text("diagram_studio.host.library.new_section_title"),
                    ))
                    .child(dialect_row)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().flex_1().child(Input::new(&new_name_input).small()))
                            .child(
                                Button::new("diagram-lib-create-blank")
                                    .small()
                                    .primary()
                                    .label(crate::localization::text(
                                        "diagram_studio.host.library.new_create_button",
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let entered =
                                            create_name_input.read(cx).value().trim().to_owned();
                                        let name = if entered.is_empty() {
                                            crate::tabs::auto_diagram_title(1)
                                        } else {
                                            entered
                                        };
                                        let diagram = build_blank_diagram(name, selected_dialect);
                                        let _ = this.persist_diagram_cached(&diagram);
                                        this.replace_diagram(diagram, window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(fg)
                    .child(crate::localization::text(
                        "diagram_studio.host.library.recent_section_title",
                    )),
            )
            .child(list)
            .into_any_element()
    }

    fn render_ai_convert_modal(
        &self,
        state: &AiConvertModalState,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme();
        let bg = theme.popover;
        let border = theme.border;
        let muted = theme.muted_foreground;
        let fg = theme.foreground;
        let secondary_bg = theme.secondary;

        let target_dialect = state.target_dialect;

        let mut dialect_row = div().flex().flex_wrap().gap(px(6.0));
        for dialect in ALL_DIALECTS {
            let active = dialect == target_dialect;
            dialect_row = dialect_row.child(
                Button::new(("diagram-ai-dialect", dialect as usize))
                    .xsmall()
                    .label(dialect_label(dialect))
                    .when(active, |b| b.primary())
                    .when(!active, |b| b.outline())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(HostModal::AiConvert(ref mut s)) = this.active_modal {
                            s.target_dialect = dialect;
                            if !s.ddl_text.trim().is_empty() {
                                s.proposal =
                                    Some(validate_ai_conversion_response(&s.ddl_text, dialect));
                            }
                            cx.notify();
                        }
                    })),
            );
        }

        let prompt_preview = match &state.cached_prompt {
            Some((prompt_text, baseline_ddl, preview_slice)) => {
                let prompt_copy = prompt_text.clone();
                let prompt_run = prompt_text.clone();
                let baseline_load = baseline_ddl.clone();
                let ddl_input_load = state.ddl_input.clone();
                let running = state.running_ai;
                let preview_slice = preview_slice.clone();

                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(div().text_size(px(12.0)).text_color(fg).child(
                        crate::localization::text(
                            "diagram_studio.host.ai_convert.prompt_section_title",
                        ),
                    ))
                    .child(
                        div()
                            .id("diagram-ai-prompt-preview")
                            .p(px(8.0))
                            .rounded(px(6.0))
                            .bg(secondary_bg)
                            .max_h(px(110.0))
                            .overflow_y_scroll()
                            .text_size(px(11.0))
                            .text_color(muted)
                            .child(preview_slice),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Button::new("diagram-ai-copy-prompt")
                                    .xsmall()
                                    .outline()
                                    .label(crate::localization::text(
                                        "diagram_studio.host.ai_convert.copy_prompt_button",
                                    ))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            prompt_copy.clone(),
                                        ));
                                        cx.emit(DiagramHostEvent::Status {
                                            level: StatusLevel::Success,
                                            message: crate::localization::text(
                                                "shell.diagram.ai_prompt_copied",
                                            ),
                                        });
                                    })),
                            )
                            .child(
                                Button::new("diagram-ai-run")
                                    .xsmall()
                                    .primary()
                                    .disabled(running)
                                    .label(if running {
                                        crate::localization::text(
                                            "diagram_studio.host.ai_convert.run_ai_running",
                                        )
                                    } else {
                                        crate::localization::text(
                                            "diagram_studio.host.ai_convert.run_ai_button",
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(HostModal::AiConvert(ref mut s)) =
                                            this.active_modal
                                        {
                                            if !s.user_consent || s.running_ai {
                                                return;
                                            }
                                            s.running_ai = true;
                                        }
                                        cx.emit(DiagramHostEvent::AiConvertRequested {
                                            target_dialect,
                                            prompt: prompt_run.clone(),
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("diagram-ai-load-baseline")
                                    .xsmall()
                                    .outline()
                                    .label(crate::localization::text(
                                        "diagram_studio.host.ai_convert.load_baseline_button",
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let sql = baseline_load.clone();
                                        ddl_input_load.update(cx, |ta, cx| {
                                            ta.set_value(sql.clone(), window, cx);
                                        });
                                        if let Some(HostModal::AiConvert(ref mut s)) =
                                            this.active_modal
                                        {
                                            s.ddl_text = sql.clone();
                                            s.proposal = Some(validate_ai_conversion_response(
                                                &sql,
                                                s.target_dialect,
                                            ));
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
            }
            None => div()
                .p(px(10.0))
                .rounded(px(6.0))
                .bg(secondary_bg)
                .text_size(px(12.0))
                .text_color(muted)
                .child(crate::localization::text(
                    "diagram_studio.host.ai_convert.consent_required_notice",
                )),
        };

        let (validation_banner, parse_ok, reviewed, executable) = match &state.proposal {
            None => (
                div()
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(crate::localization::text(
                        "diagram_studio.host.ai_convert.validation_empty",
                    )),
                false,
                false,
                false,
            ),
            Some(prop) if prop.parse_ok => (
                div().text_size(px(11.0)).text_color(theme.success).child(
                    crate::localization::format(
                        "diagram_studio.host.ai_convert.validation_ok",
                        &[("entities", &prop.parsed_diagram.entities.len().to_string())],
                    ),
                ),
                true,
                prop.reviewed,
                prop.executable,
            ),
            Some(prop) => {
                let mut box_div = div().flex().flex_col().gap(px(2.0)).child(
                    div().text_size(px(11.0)).text_color(theme.danger).child(
                        crate::localization::format(
                            "diagram_studio.host.ai_convert.validation_failed",
                            &[("count", &prop.diagnostics.len().to_string())],
                        ),
                    ),
                );
                for diag in prop.diagnostics.iter().take(4) {
                    let color = if diag.severity == DiagnosticSeverity::Error {
                        theme.danger
                    } else {
                        theme.warning
                    };
                    box_div = box_div.child(div().text_size(px(11.0)).text_color(color).child(
                        SharedString::from(format!("[{}] {}", diag.code, diag.message)),
                    ));
                }
                (box_div, false, prop.reviewed, prop.executable)
            }
        };

        let sql_for_copy = state.ddl_text.clone();
        let sql_for_export = state.ddl_text.clone();
        let stem = self.session.read(cx).optimistic().name.clone();

        div()
            .w(px(720.0))
            .max_w(px(780.0))
            .rounded(px(10.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(16.0)).text_color(fg).child(
                                crate::localization::text("diagram_studio.host.ai_convert.title"),
                            ))
                            .child(div().text_size(px(12.0)).text_color(muted).child(
                                crate::localization::text(
                                    "diagram_studio.host.ai_convert.subtitle",
                                ),
                            )),
                    )
                    .child(
                        div().flex_shrink_0().child(
                            Button::new("diagram-ai-close")
                                .xsmall()
                                .outline()
                                .label(crate::localization::text(
                                    "diagram_studio.host.ai_convert.close",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.active_modal = None;
                                    cx.notify();
                                })),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().text_size(px(12.0)).text_color(fg).child(
                        crate::localization::text(
                            "diagram_studio.host.ai_convert.target_dialect_label",
                        ),
                    ))
                    .child(dialect_row),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().text_size(px(12.0)).text_color(fg).child(
                        crate::localization::text(
                            "diagram_studio.host.ai_convert.redaction_section_title",
                        ),
                    ))
                    .child(
                        Checkbox::new("diagram-ai-redact-comments")
                            .checked(state.redaction.redact_comments)
                            .label(crate::localization::text(
                                "diagram_studio.host.ai_convert.redact_comments",
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(HostModal::AiConvert(ref mut s)) = this.active_modal {
                                    s.redaction.redact_comments = *checked;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Checkbox::new("diagram-ai-redact-defaults")
                            .checked(state.redaction.redact_defaults)
                            .label(crate::localization::text(
                                "diagram_studio.host.ai_convert.redact_defaults",
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(HostModal::AiConvert(ref mut s)) = this.active_modal {
                                    s.redaction.redact_defaults = *checked;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Checkbox::new("diagram-ai-redact-definitions")
                            .checked(state.redaction.redact_definitions)
                            .label(crate::localization::text(
                                "diagram_studio.host.ai_convert.redact_definitions",
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(HostModal::AiConvert(ref mut s)) = this.active_modal {
                                    s.redaction.redact_definitions = *checked;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Checkbox::new("diagram-ai-anonymize-ids")
                            .checked(state.anonymize_identifiers)
                            .label(crate::localization::text(
                                "diagram_studio.host.ai_convert.anonymize_identifiers",
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(HostModal::AiConvert(ref mut s)) = this.active_modal {
                                    s.anonymize_identifiers = *checked;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(
                Checkbox::new("diagram-ai-consent")
                    .checked(state.user_consent)
                    .label(crate::localization::text(
                        "diagram_studio.host.ai_convert.consent_checkbox",
                    ))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if let Some(HostModal::AiConvert(ref mut s)) = this.active_modal {
                            s.user_consent = *checked;
                            cx.notify();
                        }
                    })),
            )
            .child(prompt_preview)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(div().text_size(px(12.0)).text_color(fg).child(
                        crate::localization::text(
                            "diagram_studio.host.ai_convert.review_section_title",
                        ),
                    ))
                    .child(
                        div()
                            .h(px(120.0))
                            .w_full()
                            .child(Textarea::new(&state.ddl_input).h_full()),
                    )
                    .child(validation_banner)
                    .child(
                        Checkbox::new("diagram-ai-reviewed")
                            .checked(reviewed)
                            .disabled(!parse_ok)
                            .label(crate::localization::text(
                                "diagram_studio.host.ai_convert.mark_reviewed_checkbox",
                            ))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(HostModal::AiConvert(ref mut s)) = this.active_modal
                                    && let Some(ref mut prop) = s.proposal
                                {
                                    if *checked {
                                        prop.mark_reviewed();
                                    } else {
                                        prop.reviewed = false;
                                        prop.executable = false;
                                    }
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .pt(px(6.0))
                    .border_t_1()
                    .border_color(border)
                    .child(
                        Button::new("diagram-ai-copy-sql")
                            .small()
                            .outline()
                            .disabled(!executable)
                            .label(crate::localization::text(
                                "diagram_studio.host.ai_convert.copy_sql_button",
                            ))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    sql_for_copy.clone(),
                                ));
                                cx.emit(DiagramHostEvent::Status {
                                    level: StatusLevel::Success,
                                    message: crate::localization::text(
                                        "shell.diagram.ai_sql_copied",
                                    ),
                                });
                            })),
                    )
                    .child(
                        Button::new("diagram-ai-export-sql")
                            .small()
                            .primary()
                            .disabled(!executable)
                            .label(crate::localization::text(
                                "diagram_studio.host.ai_convert.export_sql_button",
                            ))
                            .on_click(cx.listener(move |_, _, window, cx| {
                                #[cfg(not(target_arch = "wasm32"))]
                                {
                                    let name = format!(
                                        "{}_{}{}",
                                        stem.replace(' ', "_"),
                                        dialect_label(target_dialect)
                                            .to_lowercase()
                                            .replace(' ', "_"),
                                        export_suffix(ExportFormat::SqlDdl)
                                    );
                                    let sql = sql_for_export.clone();
                                    crate::file_prompt::save(
                                        &name,
                                        window,
                                        cx,
                                        move |_, path, _, cx| {
                                            let (level, message) =
                                                match std::fs::write(&path, sql.as_bytes()) {
                                                    Ok(()) => (
                                                        StatusLevel::Success,
                                                        crate::localization::format(
                                                            "shell.diagram.ai_sql_exported",
                                                            &[(
                                                                "path",
                                                                &path.display().to_string(),
                                                            )],
                                                        ),
                                                    ),
                                                    Err(err) => (
                                                        StatusLevel::Error,
                                                        crate::localization::format(
                                                            "shell.diagram.ai_sql_export_failed",
                                                            &[("error", &err.to_string())],
                                                        ),
                                                    ),
                                                };
                                            cx.emit(DiagramHostEvent::Status { level, message });
                                        },
                                    );
                                }
                                #[cfg(target_arch = "wasm32")]
                                {
                                    let _ = (&sql_for_export, &stem, window, cx);
                                }
                            })),
                    ),
            )
            .into_any_element()
    }
}

impl Render for DiagramStudioHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let modal_overlay = self.render_modal_overlay(cx);
        #[cfg(not(target_arch = "wasm32"))]
        let compare = self.render_compare(cx);
        #[cfg(target_arch = "wasm32")]
        let compare: Option<gpui::AnyElement> = None;
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .size_full()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.studio.clone()),
                    )
                    .children(compare),
            )
            .when_some(modal_overlay, |this, overlay| this.child(overlay))
    }
}

/// Builds an [`ImportResult`] from metadata fetched through
/// [`sqlly_services::metadata::MetadataService`]. Shared by initial Explorer
/// import and F26 live schema refresh.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn build_import_result_from_metadata(
    database: &str,
    dialect: Dialect,
    connection_ref: Option<String>,
    schema_filter: Option<&str>,
    table_filter: Option<(&str, &str)>,
    tables: &[sqlly_services::metadata::MetadataNode],
    columns: &[sqlly_services::metadata::BulkColumnRow],
    primary_keys: &[sqlly_services::metadata::PrimaryKeyRow],
    foreign_keys: &[sqlly_services::metadata::ForeignKeyRow],
) -> ImportResult {
    use sqlly_core::object_model::{ColumnInfo, ConstraintInfo, ObjectKind, ObjectNode};
    use sqlly_diagram_introspection::native::{
        NativeCatalogSnapshot, NativeForeignKeyRow, NativeTableInput, map_catalog_snapshot,
    };
    use sqlly_diagram_introspection::{CatalogRef, MetadataCoverage};

    let policy = dialect.identifier_policy();
    let fold_opt = |s: Option<&str>| -> String {
        s.map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| policy.fold(v))
            .unwrap_or_default()
    };
    let table_key = |schema: Option<&str>, name: &str| -> (String, String) {
        (fold_opt(schema), policy.fold(name.trim()))
    };

    let mut allowed_tables: Option<BTreeSet<(String, String)>> = None;
    if let Some((focus_schema, focus_table)) = table_filter {
        let focus = table_key(Some(focus_schema), focus_table);
        let mut set = BTreeSet::new();
        set.insert(focus.clone());
        for fk in foreign_keys {
            let from = table_key(Some(&fk.from_schema), &fk.from_table);
            let to = table_key(Some(&fk.to_schema), &fk.to_table);
            if from == focus {
                set.insert(to);
            } else if to == focus {
                set.insert(from);
            }
        }
        allowed_tables = Some(set);
    }

    let schema_filter_folded = schema_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| policy.fold(s));

    let mut cols_by_table: BTreeMap<(String, String), Vec<ColumnInfo>> = BTreeMap::new();
    for row in columns {
        let key = table_key(Some(&row.schema), &row.object);
        let entry = cols_by_table.entry(key).or_default();
        let ordinal = i32::try_from(entry.len() + 1).unwrap_or(i32::MAX);
        entry.push(ColumnInfo {
            name: row.column.clone(),
            ordinal,
            type_name: row
                .type_name
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| "varchar".to_owned()),
            max_length: 0,
            precision: 0,
            scale: 0,
            is_nullable: row.nullable.unwrap_or(true),
            is_identity: row.is_identity,
            is_computed: false,
            default_value: None,
            collation: None,
        });
    }

    let mut pks_by_table: BTreeMap<(String, String), Vec<(i64, String)>> = BTreeMap::new();
    for pk in primary_keys {
        let key = table_key(Some(&pk.schema), &pk.table);
        pks_by_table
            .entry(key)
            .or_default()
            .push((pk.key_ordinal, pk.column.clone()));
    }

    struct OwnedTable {
        node: ObjectNode,
        columns: Vec<ColumnInfo>,
        constraints: Vec<ConstraintInfo>,
    }

    let mut owned_tables: Vec<OwnedTable> = Vec::new();
    let mut included_keys: BTreeSet<(String, String)> = BTreeSet::new();

    for t in tables {
        if !matches!(t.kind, ObjectKind::Table) {
            continue;
        }
        let key = table_key(t.schema.as_deref(), &t.name);
        if let Some(ref allowed) = allowed_tables {
            if !allowed.contains(&key) {
                continue;
            }
        } else if let Some(ref want_schema) = schema_filter_folded
            && &key.0 != want_schema
        {
            continue;
        }
        if !included_keys.insert(key.clone()) {
            continue;
        }

        let mut node = ObjectNode::new(ObjectKind::Table, t.name.clone());
        if let Some(schema) = t.schema.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            node = node.with_schema(schema.to_owned());
        }
        let table_cols = cols_by_table.remove(&key).unwrap_or_default();
        let mut constraints = Vec::new();
        if let Some(mut pk_cols) = pks_by_table.remove(&key) {
            pk_cols.sort_by_key(|(ord, _)| *ord);
            let col_names: Vec<String> = pk_cols.into_iter().map(|(_, c)| c).collect();
            if !col_names.is_empty() {
                constraints.push(ConstraintInfo {
                    name: format!("PK_{}", t.name),
                    type_desc: "PRIMARY KEY".to_owned(),
                    columns: col_names,
                    definition: None,
                });
            }
        }
        owned_tables.push(OwnedTable {
            node,
            columns: table_cols,
            constraints,
        });
    }

    let native_tables: Vec<NativeTableInput<'_>> = owned_tables
        .iter()
        .map(|t| NativeTableInput {
            node: &t.node,
            columns: &t.columns,
            indexes: &[],
            constraints: &t.constraints,
            comment: None,
            coverage: MetadataCoverage::Complete,
        })
        .collect();

    let native_fks: Vec<NativeForeignKeyRow> = foreign_keys
        .iter()
        .filter(|fk| {
            let from = table_key(Some(&fk.from_schema), &fk.from_table);
            let to = table_key(Some(&fk.to_schema), &fk.to_table);
            included_keys.contains(&from) && included_keys.contains(&to)
        })
        .map(|fk| {
            let from_schema = (!fk.from_schema.trim().is_empty()).then(|| fk.from_schema.clone());
            let to_schema = (!fk.to_schema.trim().is_empty()).then(|| fk.to_schema.clone());
            NativeForeignKeyRow::new(
                fk.constraint_name.clone(),
                from_schema,
                fk.from_table.clone(),
                fk.from_column.clone(),
                to_schema,
                fk.to_table.clone(),
                fk.to_column.clone(),
            )
        })
        .collect();

    let source = CatalogRef::new(dialect, database.to_owned()).with_connection_ref(connection_ref);
    let snapshot = NativeCatalogSnapshot {
        source,
        tables: &native_tables,
        foreign_keys: &native_fks,
        views: &[],
        custom_types: &[],
        placeholders: &[],
        extra_diagnostics: &[],
    };

    map_catalog_snapshot(&snapshot)
}

/// Materializes and auto-lays out a [`Diagram`] from an [`ImportResult`].
pub fn materialize_diagram_from_import(import_result: &ImportResult, title: &str) -> Diagram {
    let dialect = import_result.source.dialect;
    let mut materialized =
        materialize_diagram(import_result, DiagramId::new(Uuid::new_v4()), title);
    if materialized.diagram.schemas.is_empty() {
        let schema_id = SchemaId::new(Uuid::new_v4());
        materialized.diagram.schemas.insert(
            schema_id,
            Schema {
                id: schema_id,
                source: None,
                name: default_schema_name(dialect).to_owned(),
                comment: None,
                comparison: NameComparison::from_dialect(dialect),
            },
        );
    }
    apply_auto_layout(&mut materialized.diagram);
    materialized.diagram
}

/// Builds a canonical, auto-laid-out [`Diagram`] from metadata fetched through
/// [`sqlly_services::metadata::MetadataService`].
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments, dead_code)]
pub fn build_diagram_from_metadata(
    database: &str,
    title: &str,
    dialect: Dialect,
    connection_ref: Option<String>,
    schema_filter: Option<&str>,
    table_filter: Option<(&str, &str)>,
    tables: &[sqlly_services::metadata::MetadataNode],
    columns: &[sqlly_services::metadata::BulkColumnRow],
    primary_keys: &[sqlly_services::metadata::PrimaryKeyRow],
    foreign_keys: &[sqlly_services::metadata::ForeignKeyRow],
) -> Diagram {
    let import_result = build_import_result_from_metadata(
        database,
        dialect,
        connection_ref,
        schema_filter,
        table_filter,
        tables,
        columns,
        primary_keys,
        foreign_keys,
    );
    materialize_diagram_from_import(&import_result, title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_introspection::{
        EditPolicy, RefreshInput, RefreshPolicy, RefreshSelection, apply_refresh_plan, plan_refresh,
    };
    use sqlly_diagram_model::{Area, AreaId, Note, NoteId, NoteStyle, Rect, Rgba8, Size};
    use sqlly_diagram_storage::FixedClock;

    #[test]
    fn library_crud_clone_identity_and_backups() {
        let repo = MemoryRepository::new(Arc::new(FixedClock::new(1_700_000_000_000)));
        let diagram = build_blank_diagram("Billing", Dialect::Postgres);
        let original_id = diagram.id;
        persist_diagram(&repo, &diagram).expect("create");

        assert_eq!(repo.list().expect("list").len(), 1);

        // Rename updates both row and stored document.
        let renamed = repo.rename(original_id, "Billing v2").expect("rename");
        assert_eq!(renamed.name, "Billing v2");
        assert_eq!(
            repo.open(original_id).expect("open").document.name,
            "Billing v2"
        );

        // Snapshot cuts a rolling backup.
        let reopened = repo.open(original_id).expect("reopen").document;
        repo.snapshot_now(original_id, &reopened).expect("snapshot");
        assert!(!repo.backups().expect("backups").is_empty());

        // Duplicate assigns a brand-new DiagramId and fresh internal IDs.
        let copy_id = DiagramId::new(Uuid::new_v4());
        let cloned_rec = repo
            .clone_diagram_with_id(original_id, copy_id, "Billing v2 (Copy)", true)
            .expect("clone");
        assert_ne!(cloned_rec.id, original_id);
        let cloned_doc = repo.open(copy_id).expect("open clone").document;
        assert_eq!(cloned_doc.id, copy_id);
        assert_ne!(
            cloned_doc.schemas.keys().next(),
            reopened.schemas.keys().next()
        );

        // Delete removes only the chosen diagram.
        repo.delete(original_id).expect("delete");
        let remaining = repo.list().expect("list after delete");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, copy_id);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn live_refresh_preserves_manual_positions_notes_and_areas() {
        use sqlly_core::object_model::ObjectKind;
        use sqlly_services::metadata::{BulkColumnRow, ForeignKeyRow, MetadataNode, PrimaryKeyRow};

        let tables_v1 = vec![MetadataNode {
            schema: Some("public".into()),
            name: "users".into(),
            kind: ObjectKind::Table,
            detail: None,
            partition_of: None,
        }];
        let cols_v1 = vec![BulkColumnRow {
            schema: "public".into(),
            object: "users".into(),
            column: "id".into(),
            type_name: Some("bigint".into()),
            nullable: Some(false),
            is_identity: true,
        }];
        let pks_v1 = vec![PrimaryKeyRow {
            schema: "public".into(),
            table: "users".into(),
            column: "id".into(),
            key_ordinal: 1,
        }];
        let fks: Vec<ForeignKeyRow> = Vec::new();

        let baseline = build_import_result_from_metadata(
            "appdb",
            Dialect::Postgres,
            Some("conn-1".into()),
            None,
            None,
            &tables_v1,
            &cols_v1,
            &pks_v1,
            &fks,
        );
        let mut diagram = materialize_diagram_from_import(&baseline, "appdb");
        let users_id = *diagram.entities.keys().next().expect("users entity");
        let manual_pos = ModelPoint {
            x: LogicalPx(42_000),
            y: LogicalPx(18_500),
        };
        diagram.layout.positions.insert(users_id, manual_pos);

        let note_id = NoteId::new(Uuid::new_v4());
        diagram.notes.insert(
            note_id,
            Note {
                id: note_id,
                text: "Keep me".into(),
                anchor: None,
                style: NoteStyle::default(),
                rect: Rect {
                    origin: ModelPoint {
                        x: LogicalPx(1000),
                        y: LogicalPx(1000),
                    },
                    size: Size {
                        w: LogicalPx(2000),
                        h: LogicalPx(1200),
                    },
                },
            },
        );
        let area_id = AreaId::new(Uuid::new_v4());
        diagram.areas.insert(
            area_id,
            Area {
                id: area_id,
                name: "Core".into(),
                color: Rgba8::NEUTRAL,
                rect: Rect {
                    origin: ModelPoint {
                        x: LogicalPx(0),
                        y: LogicalPx(0),
                    },
                    size: Size {
                        w: LogicalPx(50_000),
                        h: LogicalPx(50_000),
                    },
                },
                parent: None,
                members: vec![users_id],
                collapsed: false,
            },
        );

        // Fresh schema adds an `orders` table and an `email` column on `users`.
        let tables_v2 = vec![
            tables_v1[0].clone(),
            MetadataNode {
                schema: Some("public".into()),
                name: "orders".into(),
                kind: ObjectKind::Table,
                detail: None,
                partition_of: None,
            },
        ];
        let mut cols_v2 = cols_v1.clone();
        cols_v2.push(BulkColumnRow {
            schema: "public".into(),
            object: "users".into(),
            column: "email".into(),
            type_name: Some("text".into()),
            nullable: Some(false),
            is_identity: false,
        });
        cols_v2.push(BulkColumnRow {
            schema: "public".into(),
            object: "orders".into(),
            column: "id".into(),
            type_name: Some("bigint".into()),
            nullable: Some(false),
            is_identity: true,
        });
        let fresh = build_import_result_from_metadata(
            "appdb",
            Dialect::Postgres,
            Some("conn-1".into()),
            None,
            None,
            &tables_v2,
            &cols_v2,
            &pks_v1,
            &fks,
        );

        let source_id = *diagram.sources.keys().next().expect("source");
        let plan = plan_refresh(RefreshInput {
            source: source_id,
            dialect: Dialect::Postgres,
            baseline: &baseline,
            current: &fresh,
            diagram: &diagram,
            policy: RefreshPolicy {
                edits: EditPolicy::Ask,
            },
            renames: Vec::new(),
        });
        assert_eq!(plan.additions.len(), 1);
        assert!(!plan.updates.is_empty());

        let mut applied =
            apply_refresh_plan(&diagram, &fresh, &plan, &RefreshSelection::accept_all());
        place_new_entities_preserving_layout(&mut applied.diagram, &applied.added_entities);

        assert_eq!(applied.diagram.entities.len(), 2);
        assert_eq!(
            applied.diagram.layout.positions.get(&users_id),
            Some(&manual_pos)
        );
        assert!(applied.diagram.notes.contains_key(&note_id));
        assert!(applied.diagram.areas.contains_key(&area_id));
    }

    #[test]
    fn ai_conversion_enforces_consent_anonymization_and_review_gating() {
        let diagram = build_blank_diagram("SecretBilling", Dialect::Postgres);
        // Without consent: rejected immediately.
        let denied = format_ai_conversion_prompt(
            &diagram,
            Dialect::SqlServer,
            AiRedactionOptions::default(),
            false,
            false,
        );
        assert!(matches!(
            denied,
            Err(sqlly_diagram_io::IoError::ConsentRequired)
        ));

        // With consent + anonymization: schema names are anonymized.
        let (prompt, _baseline) = format_ai_conversion_prompt(
            &diagram,
            Dialect::SqlServer,
            AiRedactionOptions {
                redact_comments: true,
                redact_defaults: true,
                redact_definitions: true,
            },
            true,
            true,
        )
        .expect("consented prompt");
        assert!(prompt.contains("schema_1"));
        assert!(!prompt.contains("public"));

        // Static validation starts unreviewed and non-executable until explicitly marked.
        let mut proposal = validate_ai_conversion_response(
            "CREATE TABLE dbo.invoices (id INT PRIMARY KEY);",
            Dialect::SqlServer,
        );
        assert!(proposal.parse_ok);
        assert!(!proposal.reviewed);
        assert!(!proposal.executable);
        proposal.mark_reviewed();
        assert!(proposal.reviewed);
        assert!(proposal.executable);

        // Code-fence stripping handles LLM markdown blocks cleanly.
        assert_eq!(
            strip_sql_code_fences("```sql\nCREATE TABLE t (id INT);\n```"),
            "CREATE TABLE t (id INT);"
        );
    }
}
