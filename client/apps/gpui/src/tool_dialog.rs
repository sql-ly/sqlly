//! Shared plumbing for the Tools-menu admin dialogs (Backup/Restore,
//! Activity Monitor, Template Explorer, Query Store, SQL Agent, Import/
//! Export, Schema Compare, Extended Events, Designers).
//!
//! Deliberately small: a captured routing context, one typed event enum, a
//! query runner that keeps result columns (the dialogs render live grids),
//! and a grid construction helper. Each dialog stays a concrete view — there
//! is no generic dialog framework here, and there must not be one. `AppView`
//! owns tab creation, execution, and status; dialogs emit events.
//!
//! Script-first contract: every mutating admin workflow scripts reviewed SQL
//! into an editor tab via [`ToolDialogEvent::ScriptToEditor`]. None of the
//! first-generation dialogs execute destructive SQL directly.

// Browser build: swap tokio's channels/spawn for the reactor-free shim so
// the `tokio::` paths below compile unchanged.
#[cfg(target_arch = "wasm32")]
use crate::wasm_tokio as tokio;
use gpui::{AppContext as _, Context, Entity};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::{QueryEvent, Services};

use crate::app::StatusLevel;

/// Whether a tool dialog was opened against a whole server or a single
/// database. A tool reached from a right-clicked *database* node scopes its
/// view to that database; the same tool reached from the server node, the
/// command palette, the dashboard footer, or a keyboard shortcut stays
/// server-wide. Defaults to `Server` so every non-database entry point keeps
/// its existing breadth.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ToolScope {
    #[default]
    Server,
    Database,
}

/// Routing captured when a tool dialog opens: the profile it was opened for
/// and that profile's route-aware services. A profile switch after open must
/// not redirect in-flight admin work, so dialogs never re-resolve either. Nor
/// must an edit of its saved tunnel: the profile holds the hops themselves and
/// no longer names the tunnel. One whose tunnel is gone still does, and cannot
/// connect.
#[derive(Clone)]
pub struct ToolDialogContext {
    pub profile: ConnectionProfile,
    pub services: Services,
}

impl ToolDialogContext {
    pub fn new(mut profile: ConnectionProfile, services: Services) -> Self {
        // Hops that it already holds are the ones of what it was made for.
        let held = profile.inline_transport();
        if crate::connection::ConnectionStore::resolve_tunnel_profile(&mut profile).is_ok()
            && profile.tunnel_profile.take().is_some()
            && !held.is_empty()
        {
            profile.ssh_tunnel = held.ssh.clone();
            profile.transport = held;
        }
        Self {
            profile: crate::mutation_review::with_approved_changes_policy(profile),
            services,
        }
    }
}

/// The production guard's live verdict for a tool's connection. Tool
/// writes go through [`run_query`], which skips the editor's run gate, so
/// a tool that can write asks this right before it does (the unlock can
/// expire while the tool is open). Built by `AppView`; call it only from
/// event handlers, never while `AppView` itself is being updated.
pub type ProductionCheck =
    std::rc::Rc<dyn Fn(&gpui::App) -> sqlly_intel::query::safety::ProductionDecision>;

/// A tool's production lock: how it was when the tool opened, for what the
/// tool shows, and the [`ProductionCheck`] to ask before each write.
#[derive(Clone)]
pub struct ProductionLock {
    pub locked_at_open: bool,
    check: ProductionCheck,
}

impl ProductionLock {
    pub fn new(
        at_open: sqlly_intel::query::safety::ProductionDecision,
        check: ProductionCheck,
    ) -> Self {
        Self {
            locked_at_open: is_locked(at_open),
            check,
        }
    }

    /// Whether production is locked now. Same rule as [`ProductionCheck`]:
    /// only from event handlers.
    pub fn is_locked(&self, cx: &gpui::App) -> bool {
        is_locked((self.check)(cx))
    }
}

fn is_locked(decision: sqlly_intel::query::safety::ProductionDecision) -> bool {
    decision == sqlly_intel::query::safety::ProductionDecision::ReadOnly
}

/// A lock whose verdict a test changes while the tool is open.
#[cfg(test)]
pub(crate) fn test_production_lock() -> (
    ProductionLock,
    std::rc::Rc<std::cell::Cell<sqlly_intel::query::safety::ProductionDecision>>,
) {
    use sqlly_intel::query::safety::ProductionDecision;
    let now = std::rc::Rc::new(std::cell::Cell::new(ProductionDecision::NotProduction));
    let asked = now.clone();
    let check: ProductionCheck = std::rc::Rc::new(move |_: &gpui::App| asked.get());
    (ProductionLock::new(now.get(), check), now)
}

/// What a tool dialog asks of `AppView`. Dialogs stay passive: they never
/// open tabs, run SQL against the workbench, or write the status bar
/// themselves.
#[derive(Clone)]
pub enum ToolDialogEvent {
    /// Open the SQL in a new editor tab for review (the safe default for
    /// every mutating admin workflow).
    ScriptToEditor { sql: String },
    /// Open reviewed SQL pinned to a captured destination connection. Used by
    /// cross-connection tools so a later workbench switch cannot redirect the
    /// script to the wrong server or database.
    ScriptToEditorForProfile {
        sql: String,
        profile: Box<ConnectionProfile>,
    },
    /// Open the SQL in a new editor tab AND execute it immediately on the
    /// active connection. Emitted by the history browser's Run action for
    /// saved (pinned) queries the user already trusts — the deliberate
    /// exception to the review-first contract above, and only for SQL the
    /// user personally ran or pinned before. `AppView` must create the tab
    /// exactly like [`Self::ScriptToEditor`] and then trigger the same
    /// execute path the Run command uses on that new tab.
    ScriptToEditorAndRun { sql: String },
    /// Like [`Self::ScriptToEditorForProfile`], but execute immediately on the
    /// pinned maintenance database after tab creation (every execute gate still
    /// applies).
    ScriptToEditorForProfileAndRun {
        sql: String,
        profile: Box<ConnectionProfile>,
    },
    /// Put `text` at the caret of the open editor tab (or a new tab when
    /// none is open). The Command Helper's Insert: the command and its
    /// required arguments, ready to edit. Nothing runs.
    InsertInEditor { text: String },
    /// [`Self::ScriptToEditorForProfileAndRun`] for a database rename: once
    /// the run succeeds, tabs and the saved connection that pointed at
    /// `old_name` on `server_id` follow it to `new_name`.
    RenameDatabaseAndRun {
        sql: String,
        profile: Box<ConnectionProfile>,
        server_id: uuid::Uuid,
        old_name: String,
        new_name: String,
        /// The run already ends other sessions first; an in-use refusal
        /// then has no retry to offer.
        disconnect_others: bool,
    },
    /// Surface a status-bar message.
    Status { level: StatusLevel, message: String },
    /// A database dump finished (export dialog or scheduled run).
    DumpCompleted {
        message: String,
        level: StatusLevel,
        primary_path: Option<std::path::PathBuf>,
        cancelled: bool,
    },
    /// A native restore ended.
    RestoreCompleted {
        message: String,
        level: StatusLevel,
        cancelled: bool,
    },
    /// A database dump export job started.
    DumpStarted { output_path: std::path::PathBuf },
    /// Open Run SQL File with a preselected path (plan 173).
    #[cfg(not(target_arch = "wasm32"))]
    RunSqlFile { path: std::path::PathBuf },
    /// A cross-connection data transfer started. Its end comes through the
    /// task, not as an event: the pane may be gone by then.
    #[cfg(not(target_arch = "wasm32"))]
    TransferStarted(crate::background_tasks::ReportedTask),
    /// Persist a scheduled dump from the schedule-mode dialog.
    SaveDumpSchedule {
        schedule: Box<crate::dump_schedule::DumpSchedule>,
    },
    /// Open a sibling admin pane. Routed as an event rather than a dispatched
    /// action because a popped-out pane lives in its own OS window, where
    /// `Window::dispatch_action` never reaches `AppView` — the entity
    /// subscription does.
    OpenTool(AdminToolLink),
    /// Open the Save Schema Snapshot dialog for a live database (Schema
    /// Compare's per-side Snapshot button, Schema History's Take Snapshot).
    /// `profile.database` names the database to capture.
    SaveSchemaSnapshot { profile: Box<ConnectionProfile> },
    /// Dismiss the dialog.
    Close,
    /// Open the AI drawer's Ask lane seeded with a prepared prompt; never
    /// executes anything.
    AnalyzeWithAi {
        prompt: crate::ai_history_prompt::AiPrompt,
    },
}

/// The sibling admin panes the Server Dashboard links to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminToolLink {
    ActivityMonitor,
    QueryInsights,
    DiskUsage,
    RedisMemoryAnalyzer,
    RedisClusterTopology,
    ClickHouseHealthDoctor,
    ClickHouseStorageStudio,
    OracleEnterpriseStudio,
}

/// One result set from an admin query, with its column metadata (unlike the
/// security dialog's row-only collector — the tool dialogs feed grids).
#[derive(Clone, Debug, Default)]
pub struct ToolQuerySet {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

/// What a masked cell shows in a tool grid: a fixed-width run of bullets,
/// so neither the value nor its length is disclosed.
pub(crate) const MASKED_CELL: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

/// Indices of the columns the masking rules hide for this connection: the
/// global patterns (`*password*`, `*token*`, …) and the profile's own
/// include / exclude overrides, with the same precedence as the results
/// grid. Tool grids have no single source table, so a table-scoped rule
/// applies to every column of that name, and one for all columns of a table
/// when `words`, the names in the query, include the table. `engine` is the
/// one that named the columns, if it is known.
pub(crate) fn masked_column_indices(
    engine: Option<sqlly_core::DatabaseType>,
    columns: &[ResultColumn],
    rules: &crate::masking_rules::MaskingRules,
    overrides: &sqlly_core::MaskingOverrides,
    words: &[String],
) -> Vec<usize> {
    columns
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            crate::masking_rules::should_mask_column_of(
                engine,
                rules,
                overrides,
                &c.name,
                None,
                Some(words),
            )
        })
        .map(|(i, _)| i)
        .collect()
}

/// The columns masked for the results of `sql` on `profile`, by the rules and
/// the connection's masks as saved now and by the statement's own `mask=`.
pub(crate) fn masked_in_results_of(
    columns: &[ResultColumn],
    sql: &str,
    profile: &sqlly_core::ConnectionProfile,
) -> Vec<usize> {
    let engine = Some(profile.database_type);
    if result_is_hidden(engine, Some(sql), profile) {
        return (0..columns.len()).collect();
    }
    masked_in_results_from(engine, columns, sql, profile)
}

/// Whether nothing of the result of `sql` may be shown, because a document
/// store can return a masked value under another name. See
/// [`hides_whole_result`](sqlly_services::masking::hides_whole_result).
pub(crate) fn result_is_hidden(
    engine: Option<sqlly_core::DatabaseType>,
    sql: Option<&str>,
    profile: &sqlly_core::ConnectionProfile,
) -> bool {
    let rules =
        <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
    let saved = crate::connection::ConnectionStore::global().last_masking(profile.id.0);
    let overrides = saved.as_ref().unwrap_or(&profile.masking);
    sqlly_services::masking::hides_whole_result(engine, &rules, overrides, sql)
}

/// [`masked_in_results_of`] where the engine that named the columns may be
/// another one than that of `profile`, or not known.
pub(crate) fn masked_in_results_from(
    engine: Option<sqlly_core::DatabaseType>,
    columns: &[ResultColumn],
    sql: &str,
    profile: &sqlly_core::ConnectionProfile,
) -> Vec<usize> {
    let rules =
        <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
    let saved = crate::connection::ConnectionStore::global().last_masking(profile.id.0);
    let overrides = saved.unwrap_or_else(|| profile.masking.clone());
    let words = sqlly_services::masking::identifiers_on(engine, sql);
    let mut masked = masked_column_indices(engine, columns, &rules, &overrides, &words);
    // The formats chosen per column in Settings: a mask among them counts too.
    let mut own = saved_formats();
    if own.column_overrides.keys().any(|key| key.contains('.')) {
        let sources = crate::grid_bridge::column_sources(columns, Some(sql));
        crate::result_cell_format::resolve_qualified_overrides(&mut own, columns, &sources);
    }
    let hints = crate::query_format::parse(sql);
    crate::result_cell_format::inject_directive_masks(&mut own, columns, &hints);
    if engine.is_none_or(sqlly_core::DatabaseType::is_document_store) {
        crate::result_cell_format::inject_masks_of_fields(&mut own, columns, &hints);
    }
    let asked = columns.iter().enumerate();
    let asked = asked.filter(|(_, column)| {
        let own = own.column_overrides.get(&column.name);
        own.is_some_and(|own| own.kind == crate::preferences::ResultKind::Mask)
    });
    masked.extend(asked.map(|(i, _)| i));
    masked
}

#[cfg(test)]
thread_local! {
    /// The formats a test goes by, instead of the file of whoever runs it.
    pub(crate) static TEST_FORMATS: std::cell::RefCell<
        Option<crate::preferences::ResultFormattingPreferences>,
    > = const { std::cell::RefCell::new(None) };
}

/// The formats of a test with a Mask for `column`.
#[cfg(test)]
pub(crate) fn mask_by_format_for_test(column: &str) {
    let mut formats = crate::preferences::ResultFormattingPreferences::default();
    let mask =
        crate::preferences::ColumnFormat::default_for_kind(crate::preferences::ResultKind::Mask);
    formats.column_overrides.insert(column.into(), mask);
    TEST_FORMATS.with(|own| own.replace(Some(formats)));
}

fn saved_formats() -> crate::preferences::ResultFormattingPreferences {
    #[cfg(test)]
    return TEST_FORMATS
        .with(|own| own.borrow().clone())
        .unwrap_or_default();
    #[cfg(not(test))]
    crate::preferences::ResultFormattingPreferences::load()
}

/// The columns with a Mask among the formats chosen in Settings, some of them
/// written `table.column`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn masked_formats() -> Vec<String> {
    let formats = saved_formats().column_overrides.into_iter();
    formats
        .filter(|(_, format)| format.kind == crate::preferences::ResultKind::Mask)
        .map(|(name, _)| name)
        .collect()
}

/// The columns with a Mask among the formats chosen in Settings, without the
/// table some of them name.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn mask_formats() -> Vec<String> {
    let formats = saved_formats().column_overrides.into_iter();
    formats
        .filter(|(_, format)| format.kind == crate::preferences::ResultKind::Mask)
        .map(|(name, _)| sqlly_services::masking::bare_column_name(&name).to_string())
        .collect()
}

/// Whether a Mask is among the formats chosen in Settings.
pub(crate) fn any_mask_format() -> bool {
    let mut formats = saved_formats().column_overrides.into_values();
    formats.any(|format| format.kind == crate::preferences::ResultKind::Mask)
}

/// Whether the rules, the connection's masks or a Mask format from Settings
/// cover `column` of a table. Without a table, a rule for one counts.
pub(crate) fn table_column_is_masked(
    profile: &sqlly_core::ConnectionProfile,
    schema: Option<&str>,
    table: Option<&str>,
    column: &str,
) -> bool {
    let rules =
        <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
    let saved = crate::connection::ConnectionStore::global().last_masking(profile.id.0);
    let overrides = saved.unwrap_or_else(|| profile.masking.clone());
    let by_rule = match table {
        Some(table) => sqlly_services::masking::table_column_is_masked(
            &rules, &overrides, schema, table, column,
        ),
        None => crate::masking_rules::should_mask_column_of(
            Some(profile.database_type),
            &rules,
            &overrides,
            column,
            None,
            None,
        ),
    };
    let formats = saved_formats();
    let mut formats = formats.column_overrides.iter();
    by_rule
        || formats.any(|(name, format)| {
            let name = name.rsplit('.').next().unwrap_or(name);
            format.kind == crate::preferences::ResultKind::Mask && name.eq_ignore_ascii_case(column)
        })
}

/// `error` of `sql` without the values of masked columns that it quotes.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn error_with_masks(
    error: &str,
    sql: &str,
    profile: &sqlly_core::ConnectionProfile,
) -> String {
    let rules =
        <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
    let saved = crate::connection::ConnectionStore::global().last_masking(profile.id.0);
    let overrides = saved.unwrap_or_else(|| profile.masking.clone());
    let engine = profile.database_type;
    sqlly_services::masking::mask_error_values_on(engine, &rules, &overrides, sql, error)
}

/// The saved masks that [`masked_in_results_of`] goes by, to tell when a view
/// must be masked again.
pub(crate) type SavedMasks = ([usize; 2], Vec<Option<sqlly_core::MaskingOverrides>>);

pub(crate) fn saved_masks<'a>(
    profiles: impl IntoIterator<Item = &'a sqlly_core::ConnectionProfile>,
) -> SavedMasks {
    let store = crate::connection::ConnectionStore::global();
    let of = |profile: &sqlly_core::ConnectionProfile| store.last_masking(profile.id.0);
    (
        [
            crate::preferences::masking_rules_revision(),
            crate::preferences::result_formatting_revision(),
        ],
        profiles.into_iter().map(of).collect(),
    )
}

impl ToolQuerySet {
    /// A copy for display with every non-null cell of `masked` columns
    /// replaced by [`MASKED_CELL`]. Grids that show data outside the results
    /// pane (the KQL debugger's previews, join samples and what-if diffs)
    /// build from this so a column masked in the results grid is never
    /// readable there.
    pub(crate) fn masked_for_display(&self, masked: &[usize]) -> ToolQuerySet {
        if masked.is_empty() {
            return self.clone();
        }
        ToolQuerySet {
            columns: self.columns.clone(),
            rows: self
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .enumerate()
                        .map(|(i, cell)| {
                            if masked.contains(&i) && !matches!(cell, CellValue::Null) {
                                CellValue::String(MASKED_CELL.to_string())
                            } else {
                                cell.clone()
                            }
                        })
                        .collect()
                })
                .collect(),
        }
    }
}

/// Everything an admin query produced. `error` carries the first error event
/// (permission failures land here as honest text, not empty grids).
#[derive(Clone, Debug, Default)]
pub struct ToolQueryOutcome {
    pub sets: Vec<ToolQuerySet>,
    pub error: Option<String>,
}

/// Hard per-set row bound for admin surfaces. Live monitors and top-query
/// views are summaries; anything larger belongs in a real query tab.
pub const TOOL_QUERY_ROW_CAP: usize = 500;

/// Run `sql` on the dialog's captured route and collect bounded result sets
/// with columns. Row batches beyond [`TOOL_QUERY_ROW_CAP`] per set are
/// dropped (the truncation is visible: `truncated` flips on the set's
/// outcome via row count == cap).
pub async fn execute_collect(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
) -> ToolQueryOutcome {
    execute_collect_with_cap(services, profile, sql, TOOL_QUERY_ROW_CAP).await
}

/// [`execute_collect`] with an explicit per-set row cap, for surfaces whose
/// consumer has its own bound (the chart dashboard feeds the chart engine's
/// source-row limit rather than a 500-row grid).
pub async fn execute_collect_with_cap(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
    row_cap: usize,
) -> ToolQueryOutcome {
    let started = services.queries.execute(profile, sql, 256).await;
    collect(started, row_cap).await
}

/// [`execute_collect`] with every value whole instead of cut to the grid's
/// preview, for a caller that compares or stores what it reads.
async fn execute_collect_whole(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
) -> ToolQueryOutcome {
    let started = services
        .queries
        .execute_full_values(profile, None, sql, 256)
        .await;
    collect(started, TOOL_QUERY_ROW_CAP).await
}

async fn collect(
    started: sqlly_core::StudioResult<sqlly_services::QueryHandle>,
    row_cap: usize,
) -> ToolQueryOutcome {
    let mut outcome = ToolQueryOutcome::default();
    let mut handle = match started {
        Ok(handle) => handle,
        Err(e) => {
            outcome.error = Some(e.to_string());
            return outcome;
        }
    };
    loop {
        match handle.events.recv().await.unwrap_or(QueryEvent::Cancelled) {
            QueryEvent::ResultSet { index, columns } => {
                if outcome.sets.len() <= index {
                    outcome.sets.resize_with(index + 1, ToolQuerySet::default);
                }
                outcome.sets[index].columns = columns;
            }
            QueryEvent::Rows { index, rows } => {
                if outcome.sets.len() <= index {
                    outcome.sets.resize_with(index + 1, ToolQuerySet::default);
                }
                let set = &mut outcome.sets[index];
                let room = row_cap.saturating_sub(set.rows.len());
                set.rows.extend(rows.into_iter().take(room));
            }
            QueryEvent::Error { message } => {
                outcome.error = Some(message);
            }
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => {
                // An error that came first says more.
                outcome
                    .error
                    .get_or_insert_with(|| sqlly_services::query::STOPPED_EARLY.to_string());
                break;
            }
            _ => {}
        }
    }
    outcome
}

/// Spawn `execute_collect` off the UI thread and hand the outcome back to
/// `on_done` on the entity. The freshness token is the caller's problem —
/// pass a generation captured before the call and compare in `on_done`.
pub fn run_query<V: 'static>(
    context: &ToolDialogContext,
    sql: String,
    cx: &mut Context<V>,
    on_done: impl FnOnce(&mut V, ToolQueryOutcome, &mut Context<V>) + 'static,
) {
    run_query_with_cap(context, sql, TOOL_QUERY_ROW_CAP, cx, on_done)
}

/// [`run_query`] with an explicit per-set row cap (see
/// [`execute_collect_with_cap`]).
pub fn run_query_with_cap<V: 'static>(
    context: &ToolDialogContext,
    sql: String,
    row_cap: usize,
    cx: &mut Context<V>,
    on_done: impl FnOnce(&mut V, ToolQueryOutcome, &mut Context<V>) + 'static,
) {
    run_collect(context, sql, Some(row_cap), cx, on_done)
}

/// [`run_query`] with every value whole instead of cut to the grid's preview,
/// for a caller that compares or stores what it reads.
pub fn run_query_whole<V: 'static>(
    context: &ToolDialogContext,
    sql: String,
    cx: &mut Context<V>,
    on_done: impl FnOnce(&mut V, ToolQueryOutcome, &mut Context<V>) + 'static,
) {
    run_collect(context, sql, None, cx, on_done)
}

/// `preview_cap` is the row cap of a read with preview values, `None` a read
/// with whole ones.
fn run_collect<V: 'static>(
    context: &ToolDialogContext,
    sql: String,
    preview_cap: Option<usize>,
    cx: &mut Context<V>,
    on_done: impl FnOnce(&mut V, ToolQueryOutcome, &mut Context<V>) + 'static,
) {
    let services = context.services.clone();
    let profile = context.profile.clone();
    // Run `execute_collect` off the UI thread as a gpui background `Task`, then
    // let one foreground task await it and update the entity.
    //
    // On native we `block_on` the query so the background task runs it to
    // completion synchronously on its own gpui background thread and never
    // suspends onto — and resumes from — a tokio worker thread. That matters
    // for tests: if the background task resumed on a tokio thread, completing
    // it would wake the foreground task from that thread, and gpui's
    // TestScheduler pins local tasks to their spawning thread — the cross-thread
    // wake aborts the whole test binary (SIGABRT). Awaiting the gpui `Task`
    // (not a raw tokio channel) keeps the foreground wake on a gpui thread.
    let task = cx.background_spawn(collect_on_background(services, profile, sql, preview_cap));
    cx.spawn(async move |this, cx| {
        if let Some(outcome) = task.await {
            this.update(cx, |this, cx| on_done(this, outcome, cx)).ok();
        }
    })
    .detach();
}

/// The error text a run stopped through [`QueryCancel::cancel`] reports.
pub const CANCELLED_MESSAGE: &str = "Stopped before the run finished";

/// A handle on a [`run_query_cancellable`] run: Stop asks the engine to
/// cancel the query (the driver releases its loop and drops the
/// connection) and the collector stops reading between events, so the
/// outcome arrives promptly with [`CANCELLED_MESSAGE`] as its error.
#[derive(Clone)]
pub struct QueryCancel {
    task_id: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    services: Services,
}

impl QueryCancel {
    pub(crate) fn new(services: Services) -> Self {
        Self {
            task_id: Default::default(),
            stop: Default::default(),
            services,
        }
    }

    /// Asks a run to stop at its next event, where there is no context to
    /// cancel the engine's side from.
    pub(crate) fn halt(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// [`execute_collect_with_cap`] under this handle. Several can run one
    /// after another; a stop ends the one running and those to come. The flag
    /// says whether the run reported its end; without it the rows may not be
    /// all of them.
    pub(crate) async fn collect(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_cap: usize,
    ) -> (ToolQueryOutcome, bool) {
        execute_collect_cancellable(
            &self.services,
            profile,
            sql,
            row_cap,
            self.task_id.clone(),
            self.stop.clone(),
        )
        .await
    }

    /// [`Self::cancel`] for a tool that is closing and has no context left.
    pub(crate) fn stop(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let task_id = self.task_id.lock().ok().and_then(|slot| slot.clone());
        if let Some(task_id) = task_id {
            let services = self.services.clone();
            crate::tokio_handle().spawn(async move {
                let _ = services.queries.cancel(&task_id).await;
            });
        }
    }

    pub fn cancel<V: 'static>(&self, cx: &mut Context<V>) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let task_id = self.task_id.lock().ok().and_then(|slot| slot.clone());
        let Some(task_id) = task_id else {
            return;
        };
        let services = self.services.clone();
        cx.background_spawn(async move {
            cancel_on_background(services, task_id).await;
        })
        .detach();
    }
}

/// [`run_query_with_cap`] whose run can be stopped from the UI: the
/// returned handle cancels it. The outcome still arrives through `on_done`
/// — with [`CANCELLED_MESSAGE`] as its error when it was stopped — so the
/// caller's freshness token works unchanged.
pub fn run_query_cancellable<V: 'static>(
    context: &ToolDialogContext,
    sql: String,
    row_cap: usize,
    cx: &mut Context<V>,
    on_done: impl FnOnce(&mut V, ToolQueryOutcome, &mut Context<V>) + 'static,
) -> QueryCancel {
    let handle = QueryCancel {
        task_id: Default::default(),
        stop: Default::default(),
        services: context.services.clone(),
    };
    let services = context.services.clone();
    let profile = context.profile.clone();
    let task_slot = handle.task_id.clone();
    let stop = handle.stop.clone();
    let task = cx.background_spawn(collect_cancellable_on_background(
        services, profile, sql, row_cap, task_slot, stop,
    ));
    cx.spawn(async move |this, cx| {
        if let Some(outcome) = task.await {
            this.update(cx, |this, cx| on_done(this, outcome, cx)).ok();
        }
    })
    .detach();
    handle
}

/// [`execute_collect_with_cap`] that publishes its task id for cancellation
/// and stops reading when the flag flips, cancelling the engine's run.
async fn execute_collect_cancellable(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
    row_cap: usize,
    task_slot: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (ToolQueryOutcome, bool) {
    let mut outcome = ToolQueryOutcome::default();
    let mut completed = false;
    let mut handle = match services.queries.execute(profile, sql, 256).await {
        Ok(handle) => handle,
        Err(e) => {
            outcome.error = Some(e.to_string());
            return (outcome, false);
        }
    };
    if let Ok(mut slot) = task_slot.lock() {
        *slot = Some(handle.task_id.clone());
    }
    let stopped =
        |stop: &std::sync::atomic::AtomicBool| stop.load(std::sync::atomic::Ordering::Relaxed);
    if stopped(&stop) {
        let _ = services.queries.cancel(&handle.task_id).await;
        outcome.error = Some(CANCELLED_MESSAGE.to_string());
        return (outcome, false);
    }
    while let Some(event) = handle.events.recv().await {
        if stopped(&stop) {
            let _ = services.queries.cancel(&handle.task_id).await;
            outcome.error = Some(CANCELLED_MESSAGE.to_string());
            break;
        }
        match event {
            QueryEvent::ResultSet { index, columns } => {
                if outcome.sets.len() <= index {
                    outcome.sets.resize_with(index + 1, ToolQuerySet::default);
                }
                outcome.sets[index].columns = columns;
            }
            QueryEvent::Rows { index, rows } => {
                if outcome.sets.len() <= index {
                    outcome.sets.resize_with(index + 1, ToolQuerySet::default);
                }
                let set = &mut outcome.sets[index];
                let room = row_cap.saturating_sub(set.rows.len());
                set.rows.extend(rows.into_iter().take(room));
            }
            QueryEvent::Error { message } => {
                outcome.error = Some(if stopped(&stop) {
                    CANCELLED_MESSAGE.to_string()
                } else {
                    message
                });
            }
            QueryEvent::Cancelled => {
                outcome.error = Some(CANCELLED_MESSAGE.to_string());
                break;
            }
            QueryEvent::Completed { .. } => {
                completed = true;
                break;
            }
            _ => {}
        }
    }
    (outcome, completed)
}

async fn collect_cancellable_on_background(
    services: Services,
    profile: ConnectionProfile,
    sql: String,
    row_cap: usize,
    task_slot: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Option<ToolQueryOutcome> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let run = execute_collect_cancellable(&services, &profile, &sql, row_cap, task_slot, stop);
        Some(crate::tokio_handle().block_on(run).0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::tokio_handle()
            .spawn(async move {
                execute_collect_cancellable(&services, &profile, &sql, row_cap, task_slot, stop)
                    .await
                    .0
            })
            .await
            .ok()
    }
}

async fn cancel_on_background(services: Services, task_id: String) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::tokio_handle().block_on(async {
            let _ = services.queries.cancel(&task_id).await;
        });
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = crate::tokio_handle()
            .spawn(async move {
                let _ = services.queries.cancel(&task_id).await;
            })
            .await;
    }
}

/// The background half of [`run_query_with_cap`]: run the collection to
/// completion on the calling gpui background thread (native: `block_on`, so
/// the task never resumes from a tokio worker; wasm: the reactor-free shim).
async fn collect_on_background(
    services: Services,
    profile: ConnectionProfile,
    sql: String,
    preview_cap: Option<usize>,
) -> Option<ToolQueryOutcome> {
    let read = async move {
        match preview_cap {
            Some(cap) => execute_collect_with_cap(&services, &profile, &sql, cap).await,
            None => execute_collect_whole(&services, &profile, &sql).await,
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(crate::tokio_handle().block_on(read))
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::tokio_handle().spawn(read).await.ok()
    }
}

/// Run an arbitrary `sqlly-services` future off the UI thread and deliver its
/// result to the entity on the foreground thread. Native work gets a tokio
/// blocking thread: opening an SSH tunnel overflowed the small stack of gpui's
/// background threads, which ends the app (see [`crate::run_on_tokio`]). Tests
/// block a gpui thread instead, so TestScheduler local wakes stay on gpui
/// threads. The browser uses the reactor-free shim.
pub fn run_async_service<V, T, Fut>(
    cx: &mut Context<V>,
    fut: Fut,
    on_done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) where
    V: 'static,
    T: Send + 'static,
    Fut: std::future::Future<Output = T> + Send + 'static,
{
    #[cfg(all(not(target_arch = "wasm32"), not(test)))]
    let fut = crate::run_on_tokio(fut);
    let task = cx.background_spawn(async move {
        #[cfg(all(not(target_arch = "wasm32"), not(test)))]
        {
            Some(fut.await)
        }
        #[cfg(all(not(target_arch = "wasm32"), test))]
        {
            Some(crate::tokio_handle().block_on(fut))
        }
        #[cfg(target_arch = "wasm32")]
        {
            crate::tokio_handle().spawn(fut).await.ok()
        }
    });
    cx.spawn(async move |this, cx| {
        if let Some(outcome) = task.await {
            this.update(cx, |this, cx| on_done(this, outcome, cx)).ok();
        }
    })
    .detach();
}

/// Build a themed `SqllyDataTable` for one result set. `None` when the set
/// has no columns (nothing to show).
/// Collapse newlines in a string cell to single spaces so the grid can shape it
/// as one line. Non-string cells and newline-free strings pass through untouched
/// (no allocation), so this is cheap for the common case.
fn single_line_cell(cell: &CellValue) -> CellValue {
    match cell {
        CellValue::String(s) if s.contains(['\n', '\r']) => {
            CellValue::String(s.replace("\r\n", " ").replace(['\n', '\r'], " "))
        }
        other => other.clone(),
    }
}

/// The grid config for a tool pane: the user's Results type defaults
/// (integers without decimals, the decimal/date/boolean formats, the NULL
/// marker, motion) so tool grids read like the results grid. The crate's
/// bare `GridConfig::default()` renders every integer column — counts,
/// ranks, session ids — with two decimals ("76.00"). Per-column-name
/// overrides and conditional-formatting rules are keyed to query result
/// columns, so they stay off here.
#[cfg(test)]
fn tool_grid_config_from(
    prefs: crate::preferences::ResultFormattingPreferences,
    columns: &[ResultColumn],
) -> sqlly_datatable::GridConfig {
    grid_config_from(prefs, columns, false)
}

/// `keep_column_overrides` keeps the user's per-column formats (time zone,
/// date and number formats keyed by column name). Tool dialogs drop them
/// because their system columns would pick up a user column's format; data
/// grids over user tables (Lance) keep them.
fn grid_config_from(
    mut prefs: crate::preferences::ResultFormattingPreferences,
    columns: &[ResultColumn],
    keep_column_overrides: bool,
) -> sqlly_datatable::GridConfig {
    if !keep_column_overrides {
        prefs.column_overrides.clear();
    }
    let mut config = crate::grid_bridge::build_grid_config(None, &prefs, columns);
    config.conditional_rules.clear();
    config
}

pub fn build_result_grid(set: &ToolQuerySet, cx: &mut gpui::App) -> Option<Entity<SqllyDataTable>> {
    build_result_grid_with_column_limit(set, TOOL_GRID_MAX_CHARS, cx)
}

/// Like [`build_result_grid`], borrowing columns and rows without cloning into
/// a [`ToolQuerySet`].
#[cfg(not(target_arch = "wasm32"))]
pub fn build_result_grid_from_slices(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    build_grid(
        columns,
        rows,
        None::<NoMenu>,
        false,
        TOOL_GRID_MAX_CHARS,
        cx,
    )
}

/// Most decimals [`build_figures_grid`] shows.
#[cfg(not(target_arch = "wasm32"))]
const FIGURE_DECIMALS: usize = 3;

/// Like [`build_result_grid_from_slices`], for figures the app worked out
/// itself: a column shows no more decimals than its values have, so "2 cores"
/// does not read as 2.000000, and every number is right-aligned.
#[cfg(not(target_arch = "wasm32"))]
pub fn build_figures_grid(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    figures_grid(columns, rows, FIGURE_DECIMALS, cx)
}

/// [`build_figures_grid`] with up to `max_decimals`, for values that are
/// already rounded, such as a price per query.
pub fn figures_grid(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    max_decimals: usize,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = figure_columns(columns);
    let config = figures_config(
        crate::preferences::ResultFormattingPreferences::load(),
        &columns,
        rows,
        max_decimals,
    );
    build_grid_with(
        &columns,
        rows,
        None::<NoMenu>,
        config,
        TOOL_GRID_MAX_CHARS,
        cx,
    )
}

/// Kusto's `long` under a name the grid reads as a whole number. It reads
/// `long` itself as text, because that is what it is in Oracle.
pub(crate) fn figure_columns(columns: &[ResultColumn]) -> Vec<ResultColumn> {
    columns
        .iter()
        .cloned()
        .map(|mut column| {
            if column.data_type.eq_ignore_ascii_case("long") {
                column.data_type = "bigint".to_string();
            }
            column
        })
        .collect()
}

fn figures_config(
    prefs: crate::preferences::ResultFormattingPreferences,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    max_decimals: usize,
) -> sqlly_datatable::GridConfig {
    let mut config = grid_config_from(prefs, columns, false);
    for (index, column) in config.column_overrides.iter_mut().enumerate() {
        if let Some(number) = &mut column.number {
            number.alignment = sqlly_datatable::TextAlignment::Right;
            if let Some(needed) = figure_decimals(rows, index, max_decimals) {
                number.decimals = number.decimals.min(needed);
            }
        }
    }
    config
}

/// The decimals the numbers of a column need, `None` without any number.
fn figure_decimals(rows: &[Vec<CellValue>], column: usize, max_decimals: usize) -> Option<usize> {
    rows.iter()
        .filter_map(|row| match row.get(column) {
            Some(CellValue::F64(value)) if value.is_finite() => {
                let text = format!("{value:.max_decimals$}");
                let fraction = text.split_once('.').map_or("", |(_, fraction)| fraction);
                Some(fraction.trim_end_matches('0').len())
            }
            Some(CellValue::I64(_)) => Some(0),
            _ => None,
        })
        .max()
}

pub(crate) fn build_result_grid_with_column_limit(
    set: &ToolQuerySet,
    max_chars: u32,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    build_grid(
        &set.columns,
        &set.rows,
        None::<NoMenu>,
        false,
        max_chars,
        cx,
    )
}

/// A result grid over user data: keeps per-column format overrides and
/// installs `provider` as the right-click menu (cells, rows and headers).
/// Only the native Lance views use it.
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub fn build_data_grid(
    set: &ToolQuerySet,
    provider: impl sqlly_datatable::ContextMenuProvider,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    build_grid(
        &set.columns,
        &set.rows,
        Some(provider),
        true,
        TOOL_GRID_MAX_CHARS,
        cx,
    )
}

/// Like [`build_data_grid`], borrowing columns and rows directly instead of
/// requiring a cloned [`ToolQuerySet`].
#[cfg(not(target_arch = "wasm32"))]
pub fn build_data_grid_from_slices(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    provider: impl sqlly_datatable::ContextMenuProvider,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    build_grid(columns, rows, Some(provider), true, TOOL_GRID_MAX_CHARS, cx)
}

/// A result grid (no per-column format overrides) with `provider` as its
/// right-click menu.
pub fn build_result_grid_with_menu(
    set: &ToolQuerySet,
    provider: impl sqlly_datatable::ContextMenuProvider,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    build_grid(
        &set.columns,
        &set.rows,
        Some(provider),
        false,
        TOOL_GRID_MAX_CHARS,
        cx,
    )
}

/// Like [`build_result_grid_with_menu`], borrowing columns and rows directly.
#[cfg(not(target_arch = "wasm32"))]
pub fn build_result_grid_with_menu_from_slices(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    provider: impl sqlly_datatable::ContextMenuProvider,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    build_grid(
        columns,
        rows,
        Some(provider),
        false,
        TOOL_GRID_MAX_CHARS,
        cx,
    )
}

/// Type placeholder for "no custom menu"; never constructed.
struct NoMenu;

impl sqlly_datatable::ContextMenuProvider for NoMenu {
    fn menu_items(
        &self,
        _: &sqlly_datatable::ContextMenuRequest,
    ) -> Vec<sqlly_datatable::ContextMenuItem> {
        Vec::new()
    }
}

/// Widest a tool grid column grows to fit its values, in characters.
const TOOL_GRID_MAX_CHARS: u32 = 48;

fn build_grid<P: sqlly_datatable::ContextMenuProvider>(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    provider: Option<P>,
    keep_column_overrides: bool,
    max_chars: u32,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    let config = grid_config_from(
        crate::preferences::ResultFormattingPreferences::load(),
        columns,
        keep_column_overrides,
    );
    build_grid_with(columns, rows, provider, config, max_chars, cx)
}

fn build_grid_with<P: sqlly_datatable::ContextMenuProvider>(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    provider: Option<P>,
    config: sqlly_datatable::GridConfig,
    max_chars: u32,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    if columns.is_empty() {
        return None;
    }
    // The grid paints every cell as a single shaped line, and GPUI's shaper
    // panics ("text argument should not contain newlines") on an embedded
    // newline. Tool-dialog result sets routinely carry multi-line SQL
    // (Query Insights' `query_sql_text`, Extended Events), so collapse newlines
    // to spaces for display. Callers keep the untouched `rows` for their
    // "open the reviewed SQL" actions, so the full text is never lost.
    let display_rows: Vec<Vec<CellValue>> = rows
        .iter()
        .map(|row| row.iter().map(single_line_cell).collect())
        .collect();
    let mut data = crate::grid_bridge::build_grid_data(None, columns, &display_rows).ok()?;
    crate::grid_bridge::size_preview_columns(&mut data, &config, max_chars);
    // Builder-supplied theme keeps the grid host-themed; a post-build
    // `state.theme` write is overwritten by the widget's own palette on the
    // next render.
    let theme = crate::grid_bridge::build_grid_theme();
    let mut builder = SqllyDataTable::builder(data)
        .config(config)
        .context_menu_visibility(crate::grid_bridge::grid_menu_tooltip_policy);
    if let Some(provider) = provider {
        builder = builder.context_menu_provider(provider);
    }
    let view = builder.theme(theme).build(cx);
    let grid = cx.new(|_cx| view);
    cx.default_global::<ToolGridRegistry>().register(&grid);
    Some(grid)
}

/// Every grid built by [`build_grid`]. These grids belong to tool dialogs and
/// the Lance views rather than to a results view, so the theme switch cannot
/// reach them through `ResultsView::refresh_grid_themes`; it walks this list
/// instead (see [`refresh_tool_grid_themes`]). Dropped grids are pruned as
/// new ones register.
#[derive(Default)]
struct ToolGridRegistry(Vec<gpui::WeakEntity<SqllyDataTable>>);

impl gpui::Global for ToolGridRegistry {}

impl ToolGridRegistry {
    fn register(&mut self, grid: &Entity<SqllyDataTable>) {
        self.0.retain(|grid| grid.upgrade().is_some());
        self.0.push(grid.downgrade());
    }
}

/// Push the current app theme into every live grid built by
/// [`build_result_grid`] / `build_data_grid`. The builder bakes the palette
/// in at creation, so without this they keep the old theme after a switch.
pub fn refresh_tool_grid_themes(cx: &mut gpui::App) {
    let Some(registry) = cx.try_global::<ToolGridRegistry>() else {
        return;
    };
    let grids: Vec<Entity<SqllyDataTable>> = registry
        .0
        .iter()
        .filter_map(|grid| grid.upgrade())
        .collect();
    let theme = crate::grid_bridge::build_grid_theme();
    for grid in grids {
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.theme = theme.clone();
            cx.notify();
        });
    }
}

/// First DISPLAY row of a grid selection (cell or whole-row selections), if
/// any. Display rows follow the grid's current sort/filter — never index a
/// pane's own row vector with this; use [`selected_source_row`].
pub fn selected_row(sel: &sqlly_datatable::Selection) -> Option<usize> {
    use sqlly_datatable::Selection;
    match sel {
        Selection::Cell(row, _) | Selection::Row(row) => Some(*row),
        Selection::CellRange(r1, _, r2, _) | Selection::RowRange(r1, r2) => Some((*r1).min(*r2)),
        Selection::Cells(cells) => cells.first().map(|(row, _)| *row),
        Selection::Rows(rows) => rows.first().copied(),
        _ => None,
    }
}

/// The SOURCE row (index into the rows the pane handed the grid) behind the
/// grid's selection, mapped through the grid's sort/filter. Shared by every
/// pane that acts on "the selected row" (Query Store, SQL Agent, Activity
/// Monitor, Index Analyzer, Extended Events, ...): after a header sort the
/// display row and the source row differ, and acting on the display index
/// would target a different job/session/index than the one highlighted.
pub fn selected_source_row(
    grid: &gpui::Entity<sqlly_datatable::SqllyDataTable>,
    cx: &gpui::App,
) -> Option<usize> {
    let state = grid.read(cx).state.read(cx);
    let display = selected_row(&state.selection)?;
    state.resident_row_for_display(display)
}

/// Every SOURCE row behind the grid's selection (whole rows, row ranges, or
/// the rows of selected cells), in display order without repeats.
pub fn selected_source_rows(
    grid: &gpui::Entity<sqlly_datatable::SqllyDataTable>,
    cx: &gpui::App,
) -> Vec<usize> {
    use sqlly_datatable::Selection;
    let state = grid.read(cx).state.read(cx);
    let display: Vec<usize> = match &state.selection {
        Selection::Cell(row, _) | Selection::Row(row) => vec![*row],
        Selection::CellRange(r1, _, r2, _) | Selection::RowRange(r1, r2) => {
            ((*r1).min(*r2)..=(*r1).max(*r2)).collect()
        }
        Selection::Cells(cells) => cells.iter().map(|(row, _)| *row).collect(),
        Selection::Rows(rows) => rows.clone(),
        _ => Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    display
        .into_iter()
        .filter_map(|row| state.resident_row_for_display(row))
        .filter(|row| seen.insert(*row))
        .collect()
}

/// Layout check for the tool panes' embedded grids, run after a real draw:
/// the grid's painted body must have room for at least `min_rows` data rows
/// below its header. A grid mounted in an auto-height wrapper resolves its
/// `size_full` root to zero height and paints nothing at all, even though
/// the pane holds every row.
#[cfg(test)]
pub(crate) fn assert_grid_shows_rows(
    grid: &Entity<SqllyDataTable>,
    min_rows: usize,
    what: impl AsRef<str>,
    cx: &gpui::App,
) {
    let what = what.as_ref();
    let state = grid.read(cx).state.read(cx);
    let height = f32::from(state.bounds.size.height);
    let body = height - state.header_height;
    let needed = state.row_height * min_rows as f32;
    assert!(
        body >= needed,
        "{what}: the grid painted {height}px tall ({body}px below the header), \
         which cannot show {min_rows} row(s) of {}px",
        state.row_height
    );
}

/// A tool context whose connection refuses at once (127.0.0.1:1): a pane's
/// own opening query fails fast, and the test installs the rows itself.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn unreachable_tool_context(db: sqlly_core::DatabaseType) -> ToolDialogContext {
    use sqlly_core::{SecretProvider, SecretRef};
    crate::ensure_test_tokio_runtime();
    // The opening query's connect needs a TLS provider, as `main` installs.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: "k".to_string(),
    };
    let mut profile = ConnectionProfile::sql_login("tool-test", "127.0.0.1", "sa", secret);
    profile.database_type = db;
    profile.port = 1;
    ToolDialogContext::new(profile, Services::new())
}

/// A small three-column result for a tool grid.
#[cfg(test)]
pub(crate) fn sample_tool_set(rows: usize) -> ToolQuerySet {
    ToolQuerySet {
        columns: ["name", "count", "bytes"]
            .iter()
            .map(|name| ResultColumn {
                name: (*name).to_string(),
                data_type: if *name == "name" { "varchar" } else { "bigint" }.to_string(),
                nullable: true,
            })
            .collect(),
        rows: (0..rows)
            .map(|i| {
                vec![
                    CellValue::String(format!("row{i}")),
                    CellValue::I64(i as i64),
                    CellValue::I64(1024 * i as i64),
                ]
            })
            .collect(),
    }
}

/// Test host shaped like `AppView`'s root stack: the full-size workbench,
/// then an open overlay entity as the next sibling. An overlay that renders
/// a plain block instead of the dialog chrome's absolute overlay is laid
/// out below the workbench — outside the window — in this stack, exactly
/// as in the app.
#[cfg(test)]
pub(crate) struct OverlayStack {
    pub overlay: gpui::AnyView,
}

#[cfg(test)]
impl gpui::Render for OverlayStack {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        use gpui::{ParentElement as _, Styled as _};
        gpui::div()
            .size_full()
            .child(gpui::div().size_full())
            .child(self.overlay.clone())
    }
}

/// Assert a dialog card (`dialog-card-<id>`) painted fully inside a window
/// of `window_h` points.
#[cfg(test)]
pub(crate) fn assert_card_inside_window(
    cx: &mut gpui::VisualTestContext,
    card_selector: &'static str,
    window_h: f32,
) -> gpui::Bounds<gpui::Pixels> {
    let card = cx
        .debug_bounds(card_selector)
        .unwrap_or_else(|| panic!("{card_selector} is painted"));
    let top = f32::from(card.origin.y);
    let bottom = top + f32::from(card.size.height);
    assert!(
        top >= 0.0 && bottom <= window_h,
        "{card_selector} lies inside the {window_h}px window: {card:?}"
    );
    card
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream that ends without `Completed` is not the whole answer: schema
    /// compare would call every object it did not see extra, and drop it.
    #[tokio::test]
    async fn a_read_that_stops_early_has_an_error() {
        for (ending, error) in [
            (Some(QueryEvent::Completed { elapsed_ms: 1 }), None),
            (
                Some(QueryEvent::Cancelled),
                Some(sqlly_services::query::STOPPED_EARLY),
            ),
            (None, Some(sqlly_services::query::STOPPED_EARLY)),
            (
                Some(QueryEvent::Error {
                    message: "denied".into(),
                }),
                Some("denied"),
            ),
        ] {
            let (tx, events) = tokio::sync::mpsc::channel(4);
            let rows = vec![vec![CellValue::String("orders".into())]];
            tx.send(QueryEvent::Rows { index: 0, rows }).await.unwrap();
            if let Some(ending) = ending {
                tx.send(ending).await.unwrap();
            }
            drop(tx);
            let handle = sqlly_services::QueryHandle {
                task_id: "t".into(),
                events,
            };
            let outcome = collect(Ok(handle), 10).await;
            assert_eq!(outcome.error.as_deref(), error);
            assert_eq!(outcome.sets[0].rows.len(), 1);
        }
    }

    /// Two procedures that differ only after the preview's 8 KiB must not
    /// look the same.
    #[tokio::test]
    async fn a_whole_read_keeps_long_values() {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            ":memory:",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = sqlly_core::DatabaseType::Sqlite;
        let sql = "SELECT hex(zeroblob(20000))";
        let services = Services::new();
        let length = |outcome: ToolQueryOutcome| match &outcome.sets[0].rows[0][0] {
            CellValue::String(text) => text.len(),
            other => panic!("{other:?}"),
        };
        let whole = execute_collect_whole(&services, &profile, sql).await;
        assert_eq!(length(whole), 40_000);
        let preview = execute_collect(&services, &profile, sql).await;
        assert!(length(preview) < 40_000);
    }

    /// Columns widen to fit their values, not only their header, up to the
    /// cap.
    #[gpui::test]
    fn tool_grid_columns_fit_their_values(cx: &mut gpui::TestAppContext) {
        let long = "ApproximateSearchCapability";
        let set = ToolQuerySet {
            columns: vec![sqlly_core::ResultColumn {
                name: "id".into(),
                data_type: "Utf8".into(),
                nullable: false,
            }],
            rows: vec![
                vec![CellValue::String(long.into())],
                vec![CellValue::String("x".repeat(500))],
            ],
        };
        let grid = cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            build_result_grid(&set, cx).expect("grid")
        });
        let width = cx.update(|cx| grid.read(cx).state.read(cx).data.columns[0].width);
        assert!(width > crate::grid_bridge::column_width_for_name("id"));
        assert_eq!(
            width,
            crate::grid_bridge::auto_column_width("id", 500, TOOL_GRID_MAX_CHARS)
        );
    }

    /// A theme switch must reach grids built here (tool dialogs, Lance
    /// views), not only the query results grids.
    #[gpui::test]
    fn refresh_tool_grid_themes_repaints_live_grids(cx: &mut gpui::TestAppContext) {
        let set = ToolQuerySet {
            columns: vec![sqlly_core::ResultColumn {
                name: "name".into(),
                data_type: "Utf8".into(),
                nullable: false,
            }],
            rows: vec![vec![CellValue::String("a".into())]],
        };
        let grid = cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            build_result_grid(&set, cx).expect("grid")
        });
        let expected = crate::grid_bridge::build_grid_theme();
        let stale = gpui::black();
        cx.update(|cx| {
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, _| state.theme.bg = stale);
        });
        cx.update(refresh_tool_grid_themes);
        let background = cx.update(|cx| grid.read(cx).state.read(cx).theme.bg);
        assert_eq!(background, expected.bg);
        assert_ne!(background, stale);
    }

    /// Every tool pane indexes its own row vector with the selection. After a
    /// header sort the highlighted row is a different source row, so the
    /// lookup must go through the grid's display→source mapping — otherwise
    /// "Kill session" / "Run job" / "Script index" act on another row.
    #[gpui::test]
    fn selected_source_row_follows_a_sorted_grid(cx: &mut gpui::TestAppContext) {
        let set = ToolQuerySet {
            columns: vec![sqlly_core::ResultColumn {
                name: "job".into(),
                data_type: "nvarchar".into(),
                nullable: false,
            }],
            rows: ["alpha", "bravo", "charlie"]
                .iter()
                .map(|name| vec![CellValue::String((*name).into())])
                .collect(),
        };
        let grid = cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            build_result_grid(&set, cx).expect("grid")
        });
        let select_first_display_row = |cx: &mut gpui::TestAppContext, sel| {
            cx.update(|cx| {
                let state = grid.read(cx).state.clone();
                state.update(cx, |state, _| state.selection = sel);
            })
        };
        select_first_display_row(cx, sqlly_datatable::Selection::Cell(0, 0));
        assert_eq!(cx.update(|cx| selected_source_row(&grid, cx)), Some(0));
        cx.update(|cx| {
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, _| {
                // Descending: "charlie" (source row 2) is displayed first.
                state.toggle_sort(0);
                state.toggle_sort(0);
            });
        });
        select_first_display_row(cx, sqlly_datatable::Selection::Cell(0, 0));
        assert_eq!(cx.update(|cx| selected_source_row(&grid, cx)), Some(2));
        // Whole-row selections (row-header clicks) resolve too.
        select_first_display_row(cx, sqlly_datatable::Selection::Row(0));
        assert_eq!(cx.update(|cx| selected_source_row(&grid, cx)), Some(2));
    }

    /// Tool grids used the crate's bare default config, which formats
    /// integer columns with two decimals: Redis Memory Analyzer ranks read
    /// "1.00" and key counts "76.00". They follow the Results type defaults
    /// now, without the per-column-name overrides meant for query results.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_column_shows_only_the_decimals_its_figures_have() {
        let column = |values: &[CellValue]| {
            let rows: Vec<Vec<CellValue>> = values.iter().map(|v| vec![v.clone()]).collect();
            super::figure_decimals(&rows, 0, 3)
        };
        assert_eq!(column(&[CellValue::F64(2.0), CellValue::Null]), Some(0));
        assert_eq!(
            column(&[CellValue::F64(6733.7), CellValue::F64(5.0)]),
            Some(1)
        );
        assert_eq!(column(&[CellValue::F64(1.0 / 3.0)]), Some(3));
        let price = vec![vec![CellValue::F64(0.000_42)]];
        assert_eq!(super::figure_decimals(&price, 0, 6), Some(5));
        // Whole numbers in a column that could hold fractions.
        assert_eq!(
            column(&[CellValue::I64(7), CellValue::F64(f64::NAN)]),
            Some(0)
        );
        // Without a number the user's own number format stays.
        assert_eq!(column(&[CellValue::Null, CellValue::F64(f64::NAN)]), None);
    }

    /// Kusto's `long` was read as text, so whole numbers stood on the left
    /// and fractions on the right.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn whole_numbers_and_fractions_are_both_right_aligned() {
        let columns: Vec<ResultColumn> = ["long", "int", "real"]
            .into_iter()
            .map(|data_type| ResultColumn {
                name: data_type.to_string(),
                data_type: data_type.to_string(),
                nullable: true,
            })
            .collect();
        let columns = super::figure_columns(&columns);
        let rows = vec![vec![
            CellValue::I64(1_200),
            CellValue::I64(3),
            CellValue::F64(2.5),
        ]];
        let mut prefs = crate::preferences::ResultFormattingPreferences::default();
        prefs.defaults.integer_format.alignment = crate::preferences::ResultTextAlignment::Left;
        let config = super::figures_config(prefs, &columns, &rows, 3);
        let numbers: Vec<_> = config
            .column_overrides
            .iter()
            .map(|column| column.number.as_ref().map(|n| (n.alignment, n.decimals)))
            .collect();
        let right = sqlly_datatable::TextAlignment::Right;
        assert_eq!(
            numbers,
            [Some((right, 0)), Some((right, 0)), Some((right, 1))]
        );
    }

    #[test]
    fn tool_grids_format_integer_columns_without_decimals() {
        let columns = vec![sqlly_core::ResultColumn {
            name: "sampled_keys".into(),
            data_type: "integer".into(),
            nullable: false,
        }];
        let mut prefs = crate::preferences::ResultFormattingPreferences::default();
        // A per-name override that would show the column as a decimal.
        let two_places = crate::preferences::ColumnFormat::default_for_kind(
            crate::preferences::ResultKind::Decimal,
        );
        prefs
            .column_overrides
            .insert("sampled_keys".into(), two_places);
        let config = tool_grid_config_from(prefs, &columns);
        let format = config.resolve(0, sqlly_datatable::ColumnKind::Integer);
        let (text, _) =
            sqlly_datatable::format::format_cell(&sqlly_datatable::CellValue::Integer(76), &format);
        assert_eq!(text, "76");
        assert!(config.conditional_rules.is_empty());
    }

    #[test]
    fn data_grids_keep_per_column_overrides_that_tool_grids_drop() {
        let columns = vec![sqlly_core::ResultColumn {
            name: "amount".into(),
            data_type: "integer".into(),
            nullable: false,
        }];
        let mut prefs = crate::preferences::ResultFormattingPreferences::default();
        prefs.column_overrides.insert(
            "amount".into(),
            crate::preferences::ColumnFormat::default_for_kind(
                crate::preferences::ResultKind::Decimal,
            ),
        );
        let cell = sqlly_datatable::CellValue::Integer(76);
        let render = |config: sqlly_datatable::GridConfig| {
            let format = config.resolve(0, sqlly_datatable::ColumnKind::Integer);
            sqlly_datatable::format::format_cell(&cell, &format).0
        };
        assert_eq!(
            render(grid_config_from(prefs.clone(), &columns, false)),
            "76"
        );
        assert_ne!(render(grid_config_from(prefs, &columns, true)), "76");
    }

    #[test]
    fn single_line_cell_collapses_newlines() {
        // Multi-line SQL (the Query Insights crash case) becomes one line.
        let multiline = CellValue::String("SELECT *\r\nFROM t\nWHERE x = 1".to_string());
        let CellValue::String(flat) = single_line_cell(&multiline) else {
            panic!("expected string");
        };
        assert!(!flat.contains('\n') && !flat.contains('\r'), "{flat}");
        assert_eq!(flat, "SELECT * FROM t WHERE x = 1");
        // Newline-free strings and non-strings are unchanged.
        assert_eq!(
            single_line_cell(&CellValue::String("plain".into())),
            CellValue::String("plain".into())
        );
        assert_eq!(single_line_cell(&CellValue::I64(7)), CellValue::I64(7));
    }

    /// A column the results grid masks must not be readable in a tool grid
    /// built from the same rows (the KQL debugger's Rows tab).
    #[test]
    fn masked_columns_are_hidden_in_a_display_copy() {
        let column = |name: &str| ResultColumn {
            name: name.into(),
            data_type: "string".into(),
            nullable: true,
        };
        let set = ToolQuerySet {
            columns: vec![column("User"), column("api_token"), column("Notes")],
            rows: vec![
                vec![
                    CellValue::String("ada".into()),
                    CellValue::String("s3cr3t".into()),
                    CellValue::String("n".into()),
                ],
                vec![
                    CellValue::String("bob".into()),
                    CellValue::Null,
                    CellValue::String("m".into()),
                ],
            ],
        };
        let sql = Some(sqlly_core::DatabaseType::Postgres);
        let rules = crate::masking_rules::MaskingRules::default();
        let mut overrides = sqlly_core::MaskingOverrides::default();
        let masked = masked_column_indices(sql, &set.columns, &rules, &overrides, &[]);
        assert_eq!(masked, [1], "the default `*token*` pattern");
        let shown = set.masked_for_display(&masked);
        assert_eq!(shown.rows[0][1], CellValue::String(MASKED_CELL.into()));
        assert_eq!(shown.rows[1][1], CellValue::Null, "a null stays a null");
        assert_eq!(shown.rows[0][0], set.rows[0][0]);
        assert!(!format!("{shown:?}").contains("s3cr3t"));
        // The connection's own include override masks too; exclude wins.
        overrides.include.push(sqlly_core::MaskRule {
            pattern: "notes".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
        overrides.exclude.push(sqlly_core::MaskRule {
            pattern: "api_token".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
        assert_eq!(
            masked_column_indices(sql, &set.columns, &rules, &overrides, &[]),
            [2]
        );
        // Masking switched off masks nothing.
        let off = crate::masking_rules::MaskingRules {
            enabled: false,
            ..Default::default()
        };
        assert!(masked_column_indices(sql, &set.columns, &off, &overrides, &[]).is_empty());
    }

    #[test]
    fn row_cap_bounds_each_set() {
        // Pure check of the cap arithmetic execute_collect applies.
        let mut set = ToolQuerySet::default();
        let room = TOOL_QUERY_ROW_CAP.saturating_sub(set.rows.len());
        let incoming: Vec<Vec<CellValue>> =
            (0..TOOL_QUERY_ROW_CAP + 100).map(|_| Vec::new()).collect();
        set.rows.extend(incoming.into_iter().take(room));
        assert_eq!(set.rows.len(), TOOL_QUERY_ROW_CAP);
    }
}
