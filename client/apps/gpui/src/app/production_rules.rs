//! The Production rules where the app runs, exports and approves: the row
//! limit, refused table exports, and what goes on the audit trail. The rules
//! are [`sqlly_services::audit_trail::rules`]; the browser has neither them
//! nor a trail, so there every question here answers "no rule".

use std::cell::RefCell;
use std::sync::atomic::Ordering;

use super::*;
use crate::localization;
use crate::notebook::local::caps::RowCapper;
use crate::notebook::local::run::RunCaps;
use crate::notebook::local::{Truncation, caps_message, count_text};
use crate::query_history::HistoryOutcome;

#[cfg(not(target_arch = "wasm32"))]
use sqlly_services::audit_trail::{self, AuditAction, AuditEntry, rules::Rules};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn is_production(profile: &ConnectionProfile) -> bool {
    crate::mutation_review::SafetyFeatures::effective_for_profile(
        profile,
        ConnectionStore::global(),
    )
    .is_production
}

/// `services` with every change on production put on the audit trail before it
/// is sent, whichever dialog sends it. A run that is recorded with its end, as
/// a [`Statement`], takes [`sqlly_services::query::recorded_by_caller`].
pub(crate) fn recorded(services: Services) -> Services {
    #[cfg(not(target_arch = "wasm32"))]
    {
        audit_trail::changes::recorded(services, Arc::new(is_production))
    }
    #[cfg(target_arch = "wasm32")]
    {
        services
    }
}

/// Put a change on record that goes to the database without [`Services`].
/// `what` names it and its place, never a value. `Err` holds the words for a
/// change that must not be made.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn admit_change(
    profile: &ConnectionProfile,
    sql: Option<&str>,
    what: &str,
) -> Result<(), sqlly_core::DisplayMessage> {
    audit_trail::changes::admit(profile, is_production(profile), sql, what).await
}

/// Put on record that a change [`admit_change`] let through failed.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn change_failed(profile: &ConnectionProfile, sql: Option<&str>, what: &str) {
    let subject = format!("failed: {what}");
    audit_trail::changes::ended(profile, is_production(profile), sql, &subject).await;
}

/// Put on record that a change [`admit_change`] let through was stopped.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn change_cancelled(profile: &ConnectionProfile, sql: Option<&str>, what: &str) {
    let subject = format!("cancelled: {what}");
    audit_trail::changes::ended(profile, is_production(profile), sql, &subject).await;
}

/// Put on record that a change [`admit_change`] let through was taken back.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn change_undone(profile: &ConnectionProfile, sql: Option<&str>, what: &str) {
    let subject = format!("undone: {what}");
    audit_trail::changes::ended(profile, is_production(profile), sql, &subject).await;
}

/// Put on record that nobody saw how a change [`admit_change`] let through
/// ended.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn change_unseen(profile: &ConnectionProfile, sql: Option<&str>, what: &str) {
    let subject = format!("ended, outcome not known: {what}");
    audit_trail::changes::ended(profile, is_production(profile), sql, &subject).await;
}

/// The row limit of one run, and whether the run reached it.
///
/// A run that is a single read stops at the limit. Any other goes on to its
/// end and only the rows past the limit are dropped: stopping it would undo a
/// change that returns rows, skip the statements that follow, or break an
/// open transaction.
#[derive(Default)]
pub(super) struct RowLimit {
    rows: Option<u64>,
    stops: bool,
    cut: RefCell<Option<String>>,
}

impl RowLimit {
    /// For running `sql` on `profile` as it is after the safety policy.
    /// `in_transaction`: the tab's transaction outlives the run.
    pub(super) fn of(profile: &ConnectionProfile, sql: &str, in_transaction: bool) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let rows = is_production(profile)
            .then(|| Rules::load().row_limit_for(true))
            .flatten();
        #[cfg(target_arch = "wasm32")]
        let rows = {
            let _ = profile;
            None
        };
        Self {
            rows,
            stops: rows.is_some()
                && !in_transaction
                && profile.block_all_but_select
                && is_one_read(profile.database_type, sql),
            cut: RefCell::default(),
        }
    }

    /// The caps that stop the run: a notebook cell's own, and this limit when
    /// the run may be stopped.
    pub(super) fn capper(&self, own: Option<RunCaps>) -> Option<RowCapper> {
        let mut caps = own.unwrap_or_default();
        caps.max_rows = match (caps.max_rows, self.rows.filter(|_| self.stops)) {
            (Some(own), Some(limit)) => Some(own.min(limit)),
            (own, limit) => own.or(limit),
        };
        RowCapper::new(caps)
    }

    /// What drops the rows past the limit of a run that must not be stopped.
    pub(super) fn hold(&self) -> Option<Hold> {
        (self.rows.is_some() && !self.stops).then(|| Hold::with(self))
    }

    /// `hold` dropped rows, and `note` says so.
    pub(super) fn held(&self, note: &str) {
        *self.cut.borrow_mut() = Some(note.to_string());
    }

    /// Why the run was cut short, for its messages.
    pub(super) fn note(&self, truncation: Truncation) -> String {
        if truncation.by_bytes || self.rows != Some(truncation.rows_kept) {
            return caps_message(truncation);
        }
        let note = limit_note(truncation.rows_kept);
        *self.cut.borrow_mut() = Some(note.clone());
        note
    }

    /// The run's status line: a result cut by the limit must not read as a
    /// complete one.
    pub(super) fn status(&self, message: String) -> (StatusLevel, String) {
        match self.cut.borrow().as_ref() {
            Some(note) => (StatusLevel::Warning, note.clone()),
            None => (StatusLevel::Success, message),
        }
    }
}

fn is_one_read(db: sqlly_core::DatabaseType, sql: &str) -> bool {
    sqlly_intel::query::safety::classify_select_only_for(db, sql).select_only
        && sqlly_intel::query::safety::is_single_statement_for(db, sql)
}

fn limit_note(rows: u64) -> String {
    localization::format(
        "workbench.audit_trail.row_limit_reached",
        &[("count", count_text(rows))],
    )
}

/// Drops the rows of a stream past the limit.
pub(super) struct Hold {
    capper: Option<RowCapper>,
    limit: u64,
    /// Worded when made, on the UI thread: another thread has no language.
    note: String,
    /// Result sets whose cut was reported.
    told: std::collections::HashSet<usize>,
}

impl Hold {
    /// For a run of several steps, which goes on past the limit.
    pub(super) fn of(profile: &ConnectionProfile) -> Self {
        Self::with(&RowLimit::of(profile, "", true))
    }

    fn with(limit: &RowLimit) -> Self {
        Self {
            capper: RowCapper::new(RunCaps {
                max_rows: limit.rows,
                max_bytes: None,
            }),
            limit: limit.rows.unwrap_or_default(),
            note: limit.rows.map(limit_note).unwrap_or_default(),
            told: Default::default(),
        }
    }

    /// Where it cuts, for a notebook cell's own mark.
    pub(super) fn truncation(&self) -> Truncation {
        Truncation {
            rows_kept: self.limit,
            by_bytes: false,
        }
    }

    /// Cut `event` to the limit. Returns what to tell the user, once for
    /// each result set that passes it.
    pub(super) fn pass(&mut self, event: &mut sqlly_services::QueryEvent) -> Option<String> {
        use sqlly_services::QueryEvent;
        let capper = self.capper.as_mut()?;
        let cut = match event {
            QueryEvent::Rows { index, rows } => {
                let cut = capper.admit(*index, rows);
                cut.filter(|_| self.told.insert(*index))
            }
            QueryEvent::SpillWindow {
                index,
                rows_available: rows,
                ..
            }
            | QueryEvent::RowsProgress {
                index,
                rows_seen: rows,
            } => {
                let cut = capper.observe(*index, *rows as u64);
                *rows = capper.clamp(*rows);
                cut
            }
            QueryEvent::SpillManifest { manifest } => {
                let mut cut = None;
                for set in &mut manifest.result_sets {
                    cut = cut.or(capper.observe(set.result_set_index, set.row_count as u64));
                    set.row_count = capper.clamp(set.row_count);
                }
                cut
            }
            _ => None,
        };
        cut.map(|_| self.note.clone())
    }
}

/// [`sqlly_services::run_multi_target`] under the Production rules: each
/// statement goes on record before any target runs, and a production target's
/// results are held to the row limit. The last value is set once one was cut.
pub(super) fn run_targets(
    specs: Vec<sqlly_services::MultiTargetSpec>,
    sql: String,
    row_buffer: usize,
    max_concurrency: usize,
) -> (
    sqlly_services::MultiTargetHandle,
    impl Future<Output = ()> + use<>,
    Arc<std::sync::OnceLock<String>>,
) {
    let limits: Vec<RowLimit> = specs
        .iter()
        .map(|s| RowLimit::of(&s.profile, &sql, false))
        .collect();
    let statements = specs
        .iter()
        .map(|s| Statement::new(&s.profile, &sql))
        .collect();
    run_within(&limits, statements, specs, sql, row_buffer, max_concurrency)
}

/// [`run_targets`] with the row limit and the record of each target.
fn run_within(
    limits: &[RowLimit],
    statements: Vec<Statement>,
    mut specs: Vec<sqlly_services::MultiTargetSpec>,
    sql: String,
    row_buffer: usize,
    max_concurrency: usize,
) -> (
    sqlly_services::MultiTargetHandle,
    impl Future<Output = ()> + use<>,
    Arc<std::sync::OnceLock<String>>,
) {
    use sqlly_services::{MultiTargetEvent, MultiTargetHandle, QueryEvent, TargetOutcome};

    let stops: Vec<bool> = limits.iter().map(|limit| limit.stops).collect();
    let only_reads: Vec<bool> = specs
        .iter()
        .map(|s| {
            sqlly_intel::query::safety::classify_select_only_for(s.profile.database_type, &sql)
                .select_only
        })
        .collect();
    let mut holds: Vec<Hold> = limits.iter().map(Hold::with).collect();
    let was_cut = Arc::new(std::sync::OnceLock::new());
    let cut_note = Arc::clone(&was_cut);
    for spec in &mut specs {
        spec.executor = sqlly_services::query::recorded_by_caller(&spec.executor);
    }
    let executors: Vec<_> = specs.iter().map(|s| Arc::clone(&s.executor)).collect();
    let (handle, targets) =
        sqlly_services::run_multi_target(specs, sql, row_buffer, max_concurrency);
    let task_ids = Arc::clone(&handle.task_ids);
    let stop = Arc::clone(&handle.stop);
    let stopped = Arc::clone(&stop);
    let mut events = handle.events;
    let (tx, rx) = sqlly_services::multi_target_channel(row_buffer);

    let driver = async move {
        let mut started = 0;
        let mut unsent = None;
        for statement in &statements {
            if let Err(message) = statement.clone().admit().await {
                unsent = Some((HistoryOutcome::Failed, TargetOutcome::Failed { message }));
                break;
            }
            started += 1;
            if stopped.load(Ordering::SeqCst) {
                unsent = Some((HistoryOutcome::Cancelled, TargetOutcome::NotRun));
                break;
            }
        }
        if let Some((end, outcome)) = unsent {
            // Nothing runs, and the log must not say that these still do.
            for statement in &statements[..started] {
                if let Err(error) = statement.clone().ended(end, None).await {
                    tracing::error!(%error, "the end of a statement is missing from the audit log");
                }
            }
            for target_index in 0..statements.len() {
                let failed = MultiTargetEvent::TargetFinished {
                    target_index,
                    outcome: outcome.clone(),
                };
                let _ = tx.send(failed).await;
            }
            let end = MultiTargetEvent::AllFinished {
                any_failed: matches!(outcome, TargetOutcome::Failed { .. }),
                any_cancelled: matches!(outcome, TargetOutcome::NotRun),
                max_elapsed_ms: 0,
            };
            let _ = tx.send(end).await;
            return;
        }
        let pump = async move {
            while let Some(mut update) = events.recv().await {
                let mut cut = None;
                match &mut update {
                    MultiTargetEvent::Target {
                        target_index,
                        event,
                    } => {
                        if let Some(hold) = holds.get_mut(*target_index) {
                            cut = hold.pass(event).map(|text| (*target_index, text));
                        }
                    }
                    MultiTargetEvent::TargetFinished {
                        target_index,
                        outcome,
                    } => {
                        if let Some(statement) = statements.get(*target_index) {
                            let outcome = match outcome {
                                TargetOutcome::Completed { .. } => HistoryOutcome::Succeeded,
                                TargetOutcome::Failed { .. } => {
                                    let task = task_ids
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .get(*target_index)
                                        .cloned()
                                        .flatten();
                                    let sure = task.is_some_and(|task| {
                                        executors
                                            .get(*target_index)
                                            .is_some_and(|queries| surely_failed(queries, &task))
                                    });
                                    known_outcome(HistoryOutcome::Failed, false, sure)
                                }
                                TargetOutcome::Cancelled
                                    if !only_reads
                                        .get(*target_index)
                                        .copied()
                                        .unwrap_or_default() =>
                                {
                                    HistoryOutcome::Unknown
                                }
                                TargetOutcome::Cancelled | TargetOutcome::NotRun => {
                                    HistoryOutcome::Cancelled
                                }
                            };
                            if let Err(error) = statement.clone().ended(outcome, None).await {
                                tracing::error!(%error, "the end of a statement is missing from the audit log");
                            }
                        }
                    }
                    MultiTargetEvent::TargetStarted { .. }
                    | MultiTargetEvent::AllFinished { .. } => {}
                }
                if tx.send(update).await.is_err() {
                    return;
                }
                let Some((target_index, text)) = cut else {
                    continue;
                };
                let _ = cut_note.set(text.clone());
                let message = MultiTargetEvent::Target {
                    target_index,
                    event: QueryEvent::Message { text },
                };
                if tx.send(message).await.is_err() {
                    return;
                }
                if !stops.get(target_index).copied().unwrap_or_default() {
                    continue;
                }
                let task = task_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(target_index)
                    .cloned()
                    .flatten();
                if let (Some(task), Some(executor)) = (task, executors.get(target_index)) {
                    let _ = executor.cancel(&task).await;
                }
            }
        };
        futures::join!(targets, pump);
    };
    let handle = MultiTargetHandle {
        events: rx,
        task_ids: handle.task_ids,
        stop,
    };
    (handle, driver, was_cut)
}

/// Stands for the error in a message worded before there is one.
const ERROR_HOLE: &str = "\u{1}";

/// A statement the rules want on record, with the words for a run it may not
/// have; empty when they do not. Make it on the UI thread: another thread has
/// no language.
#[derive(Clone)]
pub(super) struct Statement(Option<Box<Wanted>>);

/// What goes on record, and the words for when it cannot.
#[derive(Clone)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
struct Wanted {
    profile: ConnectionProfile,
    /// The SQL of a statement, or what an export takes where.
    text: String,
    not_run: String,
    /// The log of a test.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    trail: Option<sqlly_services::audit_trail::Trail>,
}

impl Wanted {
    fn new(profile: &ConnectionProfile, text: &str) -> Box<Self> {
        Box::new(Self {
            profile: profile.clone(),
            text: text.to_string(),
            not_run: localization::format(
                "workbench.audit_trail.not_run",
                &[("error", ERROR_HOLE)],
            ),
            #[cfg(all(test, not(target_arch = "wasm32")))]
            trail: None,
        })
    }

    /// Write the entry `of` makes, off this thread.
    #[cfg(not(target_arch = "wasm32"))]
    async fn write(
        self: Box<Self>,
        of: impl FnOnce(&Self) -> AuditEntry + Send + 'static,
    ) -> Result<(), String> {
        let write = crate::tokio_handle().spawn_blocking(move || {
            let entry = of(&self);
            #[cfg(test)]
            if let Some(trail) = &self.trail {
                return trail.append(entry).map(|_| ()).map_err(|e| e.to_string());
            }
            audit_trail::record(entry).map_err(|e| e.to_string())
        });
        write.await.unwrap_or_else(|e| Err(e.to_string()))
    }
}

/// Why a statement has no result.
#[derive(Debug)]
pub(super) enum NotRun<E> {
    /// It could not be recorded, so it was never sent.
    NotRecorded(String),
    Failed(E),
}

impl<E: std::fmt::Display> std::fmt::Display for NotRun<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRecorded(why) => f.write_str(why),
            Self::Failed(error) => error.fmt(f),
        }
    }
}

impl Statement {
    pub(super) fn new(profile: &ConnectionProfile, sql: &str) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let wanted = Rules::load().records_statements(is_production(profile));
        #[cfg(target_arch = "wasm32")]
        let wanted = false;
        Self(wanted.then(|| Wanted::new(profile, sql)))
    }

    /// Put the statement on record, then run it. One that cannot be recorded
    /// is not run.
    pub(super) async fn run<T, E>(
        self,
        run: impl Future<Output = Result<T, E>>,
    ) -> Result<T, NotRun<E>> {
        self.admit().await.map_err(NotRun::NotRecorded)?;
        run.await.map_err(NotRun::Failed)
    }

    /// Put on record that the statement starts now.
    pub(super) async fn admit(self) -> Result<(), String> {
        let not_run = self
            .0
            .as_ref()
            .map(|s| s.not_run.clone())
            .unwrap_or_default();
        self.record("started", None)
            .await
            .map_err(|error| not_run.replace(ERROR_HOLE, &error))
    }

    /// Put on record how the statement ended.
    pub(super) async fn ended(
        self,
        outcome: HistoryOutcome,
        rows: Option<u64>,
    ) -> Result<(), String> {
        let how = match outcome {
            HistoryOutcome::Succeeded => "finished",
            HistoryOutcome::Failed => "failed",
            HistoryOutcome::Cancelled => "cancelled",
            HistoryOutcome::Unknown => "ended, outcome not known",
        };
        self.record(how, rows).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn record(self, how: &'static str, rows: Option<u64>) -> Result<(), String> {
        let Some(statement) = self.0 else {
            return Ok(());
        };
        let entry = move |statement: &Wanted| {
            let mut entry = AuditEntry::new(AuditAction::Query)
                .on(&statement.profile)
                .sql(&statement.text, statement.profile.database_type)
                .subject(how);
            entry.rows = rows;
            entry
        };
        statement.write(entry).await
    }

    #[cfg(target_arch = "wasm32")]
    async fn record(self, _: &'static str, _: Option<u64>) -> Result<(), String> {
        Ok(())
    }
}

fn not_recorded(error: &str) -> String {
    localization::format("workbench.audit_trail.not_recorded", &[("error", error)])
}

/// Why nothing may be exported from `profile` table by table, if so.
pub(crate) fn table_export_refusal(profile: &ConnectionProfile) -> Option<String> {
    #[cfg(not(target_arch = "wasm32"))]
    if Rules::load().blocks_table_export(is_production(profile)) {
        return Some(localization::format(
            "workbench.audit_trail.table_export_refused",
            &[("connection", &profile.name)],
        ));
    }
    #[cfg(target_arch = "wasm32")]
    let _ = profile;
    None
}

/// Data of whole tables that may leave a connection once its entry is written;
/// empty when nothing has to wait for one.
#[must_use = "nothing may be read before `admit` has answered"]
pub(crate) struct TableExport(Option<Box<Wanted>>);

impl TableExport {
    /// Put the export on record. One that cannot be recorded does not start;
    /// `Err` holds the words for it.
    pub(crate) async fn admit(self) -> Result<(), String> {
        let Some(wanted) = self.0 else {
            return Ok(());
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let not_run = wanted.not_run.clone();
            let written = wanted
                .write(|export| export_entry(&export.profile, &export.text))
                .await;
            written.map_err(|error| not_run.replace(ERROR_HOLE, &error))
        }
        #[cfg(target_arch = "wasm32")]
        {
            drop(wanted);
            Ok(())
        }
    }
}

/// Written before the first row is read, so it only says that it started.
#[cfg(not(target_arch = "wasm32"))]
fn export_entry(profile: &ConnectionProfile, what: &str) -> AuditEntry {
    AuditEntry::new(AuditAction::Export)
        .on(profile)
        .subject(format!("started: {what}"))
}

/// Let data of whole tables (`what`) leave `profile`, or refuse it where the
/// rules do. Where statements are recorded, [`TableExport::admit`] then waits
/// for the entry; elsewhere `failed` gets the words when there is none.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn admit_export<V: 'static>(
    profile: &ConnectionProfile,
    what: &str,
    cx: &mut Context<V>,
    failed: impl FnOnce(&mut V, String, &mut Context<V>) + 'static,
) -> Result<TableExport, String> {
    if let Some(refusal) = refuse_export(profile, what, cx) {
        return Err(refusal);
    }
    if audit_trail::is_on() && Rules::load().records_statements(is_production(profile)) {
        return Ok(TableExport(Some(Wanted::new(profile, what))));
    }
    note(export_entry(profile, what), cx, failed);
    Ok(TableExport(None))
}

/// Why `what` may not be exported, if so; that goes on record.
#[cfg(not(target_arch = "wasm32"))]
fn refuse_export<V: 'static>(
    profile: &ConnectionProfile,
    what: &str,
    cx: &mut Context<V>,
) -> Option<String> {
    let refusal = table_export_refusal(profile)?;
    let entry = AuditEntry::new(AuditAction::Refusal)
        .on(profile)
        .subject(what);
    note(entry, cx, |_, _, _| {});
    Some(refusal)
}

/// Record `entry` without waiting. `failed` gets the words for the user when
/// it could not be written.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn note<V: 'static>(
    entry: AuditEntry,
    cx: &mut Context<V>,
    failed: impl FnOnce(&mut V, String, &mut Context<V>) + 'static,
) {
    let write = cx
        .background_executor()
        .spawn(async move { audit_trail::record(entry) });
    cx.spawn(async move |this, cx| {
        if let Err(error) = write.await {
            tracing::error!(%error, "an action is missing from the audit log");
            let text = not_recorded(&error.to_string());
            let _ = this.update(cx, |this, cx| failed(this, text, cx));
        }
    })
    .detach();
}

/// `export` (see [`crate::results::ResultsView::export_entry`]), written to the
/// file at `path`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn saved_entry(mut export: AuditEntry, path: &std::path::Path) -> AuditEntry {
    let what = export.subject.take().unwrap_or_default();
    export.subject(format!("{what} to {}", path.display()))
}

/// Record a result written to `path`, off the UI thread.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn record_saved(
    export: AuditEntry,
    path: &std::path::Path,
) -> Result<(), sqlly_core::DisplayMessage> {
    audit_trail::record(saved_entry(export, path)).map_err(|error| {
        localization::deferred(
            "workbench.audit_trail.not_recorded",
            &[("error", error.to_string())],
        )
    })
}

/// Put on record what the user decided about an agent's proposal.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn note_proposal(
    profile: Option<&ConnectionProfile>,
    record: &sqlly_services::mcp::audit::AuditRecord,
    sql: Option<&str>,
) {
    let Some(entry) = proposal_entry(profile, record, sql) else {
        return;
    };
    crate::tokio_handle().spawn_blocking(move || {
        if let Err(error) = audit_trail::record(entry) {
            tracing::error!(%error, "a proposal decision is missing from the audit log");
        }
    });
}

/// `None` when `record` is no decision. The SQL text stays out when the
/// connection is gone: nobody then knows what in it is a value.
#[cfg(not(target_arch = "wasm32"))]
fn proposal_entry(
    profile: Option<&ConnectionProfile>,
    record: &sqlly_services::mcp::audit::AuditRecord,
    sql: Option<&str>,
) -> Option<AuditEntry> {
    use sqlly_services::mcp::audit::AuditApproval;
    let action = match record.approval {
        Some(AuditApproval::Approved) => AuditAction::Approval,
        Some(AuditApproval::Rejected) => AuditAction::Refusal,
        Some(AuditApproval::Pending | AuditApproval::Expired | AuditApproval::Executed) | None => {
            return None;
        }
    };
    let mut entry = AuditEntry::new(action);
    if let Some(profile) = profile {
        entry = entry.on(profile);
        if let Some(sql) = sql {
            entry = entry.sql(sql, profile.database_type);
        }
    }
    entry.connection_id = record.connection_id;
    entry.database = record.database.clone().or(entry.database);
    entry.reason = record.note.clone();
    entry.subject = record.proposal_id.map(|id| format!("agent proposal {id}"));
    Some(entry)
}

/// Keep the copies of the log up to date while the app is open, once for all
/// windows. The first window says when they stop because their list of targets
/// cannot be read.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn start_forwarding(cx: &mut Context<AppView>) {
    use sqlly_services::audit_trail::{Trail, forward};
    static STARTED: std::sync::Once = std::sync::Once::new();
    if cfg!(test) || !audit_trail::is_on() {
        return;
    }
    STARTED.call_once(|| {
        let (tx, mut unreadable) = tokio::sync::mpsc::unbounded_channel::<String>();
        crate::tokio_handle().spawn(forward::run(
            Trail::default_location(),
            Arc::new(forward::KeyringSecrets),
            move |error| {
                let _ = tx.send(error.to_string());
            },
        ));
        cx.spawn(async move |this, cx| {
            while let Some(error) = unreadable.recv().await {
                let shown = this.update(cx, |this, cx| {
                    let text = localization::format(
                        "workbench.audit_trail.targets_unreadable",
                        &[("error", error)],
                    );
                    this.set_status(StatusLevel::Error, text);
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
            }
        })
        .detach();
    });
}

impl AppView {
    /// Record how a statement that was put on record ended.
    pub(super) fn statement_finished(
        &mut self,
        statement: Statement,
        outcome: HistoryOutcome,
        rows: u64,
        cx: &mut Context<Self>,
    ) {
        if statement.0.is_none() {
            return;
        }
        cx.spawn(async move |this, cx| {
            if let Err(error) = statement.ended(outcome, Some(rows)).await {
                let text = not_recorded(&error);
                let _ = this.update(cx, |this, cx| {
                    this.set_status(StatusLevel::Error, text);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Record `entry`; a failure shows in the status bar.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn note_audit(&mut self, entry: AuditEntry, cx: &mut Context<Self>) {
        note(entry, cx, |this, text, cx| {
            this.set_status(StatusLevel::Error, text);
            cx.notify();
        });
    }

    /// Record a statement production's read-only rule kept from running.
    pub(super) fn note_refused_write(
        &mut self,
        profile: &ConnectionProfile,
        sql: &str,
        cx: &mut Context<Self>,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        self.note_audit(
            AuditEntry::new(AuditAction::Refusal)
                .on(profile)
                .sql(sql, profile.database_type)
                .subject("write on a read-only production connection"),
            cx,
        );
        #[cfg(target_arch = "wasm32")]
        let _ = (profile, sql, cx);
    }

    /// Record that writes on production were unlocked, and for how long.
    pub(super) fn note_unlock(
        &mut self,
        profile: &ConnectionProfile,
        minutes: u64,
        cx: &mut Context<Self>,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        self.note_audit(
            AuditEntry::new(AuditAction::Approval)
                .on(profile)
                .subject(format!("production writes unlocked for {minutes} min")),
            cx,
        );
        #[cfg(target_arch = "wasm32")]
        let _ = (profile, minutes, cx);
    }

    /// Record a scheduled dump or export. Production has none.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn note_scheduled_export(
        &mut self,
        profile: &ConnectionProfile,
        folder: &std::path::Path,
        cx: &mut Context<Self>,
    ) {
        self.note_audit(
            AuditEntry::new(AuditAction::Export)
                .on(profile)
                .subject(format!("scheduled export to {}", folder.display())),
            cx,
        );
    }

    /// Let data of whole tables (`what`) leave `profile`; the caller awaits
    /// [`TableExport::admit`] before it reads any. A refusal goes on record and
    /// is shown.
    pub(super) fn admit_table_export(
        &mut self,
        profile: &ConnectionProfile,
        what: &str,
        cx: &mut Context<Self>,
    ) -> Option<TableExport> {
        #[cfg(not(target_arch = "wasm32"))]
        let admitted = admit_export(profile, what, cx, |this: &mut Self, text, cx| {
            this.set_status(StatusLevel::Error, text);
            cx.notify();
        });
        #[cfg(target_arch = "wasm32")]
        let admitted: Result<TableExport, String> = {
            let _ = (profile, what);
            Ok(TableExport(None))
        };
        admitted
            .inspect_err(|refusal| {
                self.set_status(StatusLevel::Error, refusal.clone());
                cx.notify();
            })
            .ok()
    }

    /// Whether the rules refuse an export before the user is asked where to
    /// put it. Only a refusal goes on record here.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn refuses_table_export(
        &mut self,
        profile: &ConnectionProfile,
        what: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(refusal) = refuse_export(profile, what, cx) else {
            return false;
        };
        self.set_status(StatusLevel::Error, refusal);
        cx.notify();
        true
    }
}

/// How many rows a run delivered, whatever the results pane shows by now.
#[derive(Default)]
pub(super) struct RowTally(HashMap<usize, u64>);

impl RowTally {
    pub(super) fn note(&mut self, event: &sqlly_services::QueryEvent) {
        use sqlly_services::QueryEvent;
        // Rows arrive one batch after the other; the rest name a total.
        match event {
            QueryEvent::Rows { index, rows } => {
                *self.0.entry(*index).or_default() += rows.len() as u64;
            }
            QueryEvent::SpillWindow {
                index,
                rows_available: rows,
                ..
            }
            | QueryEvent::RowsProgress {
                index,
                rows_seen: rows,
            } => self.at_least(*index, *rows),
            QueryEvent::SpillManifest { manifest } => {
                for set in &manifest.result_sets {
                    self.at_least(set.result_set_index, set.row_count);
                }
            }
            _ => {}
        }
    }

    fn at_least(&mut self, index: usize, rows: usize) {
        let seen = self.0.entry(index).or_default();
        *seen = (*seen).max(rows as u64);
    }

    pub(super) fn total(&self) -> u64 {
        self.0.values().sum()
    }
}

/// Whether the server refused the statement of `task`, or never got it.
#[cfg(not(target_arch = "wasm32"))]
fn surely_failed(queries: &Arc<dyn sqlly_services::QueryExecutor>, task: &str) -> bool {
    use sqlly_services::RunFailure;
    matches!(
        queries.run_failure(task),
        Some(RunFailure::Answered | RunFailure::NotSent)
    )
}

#[cfg(target_arch = "wasm32")]
fn surely_failed(_: &Arc<dyn sqlly_services::QueryExecutor>, _: &str) -> bool {
    true
}

/// How a run ended, for the log. Without an end its answer was lost, and
/// nobody knows whether the statement was carried out. `surely_failed`: the
/// server said so, or never got it.
pub(super) fn known_outcome(
    shown: HistoryOutcome,
    completed: bool,
    surely_failed: bool,
) -> HistoryOutcome {
    match shown {
        HistoryOutcome::Succeeded if !completed => HistoryOutcome::Unknown,
        HistoryOutcome::Failed if !surely_failed => HistoryOutcome::Unknown,
        shown => shown,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use sqlly_core::CellValue;
    use sqlly_services::QueryEvent;

    fn limit(rows: u64) -> RowLimit {
        RowLimit {
            rows: Some(rows),
            stops: true,
            cut: RefCell::default(),
        }
    }

    fn rows(count: i64) -> QueryEvent {
        QueryEvent::Rows {
            index: 0,
            rows: (0..count).map(|n| vec![CellValue::I64(n)]).collect(),
        }
    }

    #[test]
    fn a_cell_cannot_raise_the_limit_but_can_lower_it() {
        let own = |max| {
            Some(RunCaps {
                max_rows: Some(max),
                max_bytes: None,
            })
        };
        let clamp = |own| limit(10).capper(own).unwrap().clamp(1_000);
        assert_eq!(clamp(own(500)), 10);
        assert_eq!(clamp(own(3)), 3);
        assert_eq!(clamp(None), 10);
        assert!(RowLimit::default().capper(None).is_none());
    }

    #[test]
    fn a_run_cut_by_the_limit_does_not_end_as_complete() {
        let limit = limit(10);
        assert_eq!(limit.status("ok".into()).1, "ok");
        limit.note(Truncation {
            rows_kept: 10,
            by_bytes: false,
        });
        let (_, text) = limit.status("ok".into());
        assert_ne!(text, "ok");
    }

    /// Tests never save rules in the folder of this run.
    #[test]
    fn without_saved_rules_production_is_recorded_but_not_cut_or_refused() {
        let mut profile = ConnectionProfile::sql_login(
            "prod",
            "localhost",
            "sa",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.environment = sqlly_core::ConnectionEnvironment::Production;
        profile.block_all_but_select = true;
        assert!(is_production(&profile));
        let sql = "SELECT * FROM big";
        let limit = RowLimit::of(&profile, sql, false);
        assert!(limit.capper(None).is_none() && limit.hold().is_none());
        assert_eq!(table_export_refusal(&profile), None);
        assert!(Statement::new(&profile, sql).0.is_some());
    }

    #[test]
    fn only_a_single_read_may_be_stopped() {
        let read = |sql| is_one_read(sqlly_core::DatabaseType::Postgres, sql);
        assert!(read("SELECT * FROM big"));
        for sql in [
            "UPDATE big SET x = 1 RETURNING *",
            "SELECT * FROM big; DELETE FROM log",
            "SELECT * FROM big; SELECT 1",
        ] {
            assert!(!read(sql), "{sql}");
        }
        let going_on = RowLimit {
            stops: false,
            ..limit(10)
        };
        assert!(going_on.capper(None).is_none(), "nothing stops the run");
        let mut hold = going_on.hold().unwrap();
        let mut batch = rows(12);
        let note = hold.pass(&mut batch).unwrap();
        assert!(matches!(&batch, QueryEvent::Rows { rows, .. } if rows.len() == 10));
        going_on.held(&note);
        assert_eq!(going_on.status("ok".into()).1, note);
        assert!(limit(10).hold().is_none());
    }

    #[test]
    fn a_stream_is_cut_at_the_limit_and_says_so_once() {
        let mut hold = Hold::with(&limit(5));
        let mut first = rows(3);
        assert_eq!(hold.pass(&mut first), None);
        let mut second = rows(4);
        assert!(hold.pass(&mut second).is_some());
        assert!(matches!(&second, QueryEvent::Rows { rows, .. } if rows.len() == 2));
        let mut third = rows(4);
        assert_eq!(hold.pass(&mut third), None);
        assert!(matches!(&third, QueryEvent::Rows { rows, .. } if rows.is_empty()));
    }

    /// Answers every statement with 8 rows.
    struct EightRows;

    #[async_trait::async_trait]
    impl sqlly_services::QueryExecutor for EightRows {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            _: &str,
            _: usize,
        ) -> sqlly_core::StudioResult<sqlly_services::QueryHandle> {
            let (tx, events) = tokio::sync::mpsc::channel(8);
            let columns = Vec::new();
            let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
            let _ = tx.send(rows(8)).await;
            let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
            Ok(sqlly_services::QueryHandle {
                task_id: "fake".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
            Ok(())
        }
    }

    #[test]
    fn the_limit_holds_for_one_of_several_connections() {
        let spec = |target_index: usize| sqlly_services::MultiTargetSpec {
            target_index,
            display_name: format!("target {target_index}"),
            profile: ConnectionProfile::sql_login(
                "dev",
                "localhost",
                "sa",
                sqlly_core::SecretRef {
                    provider: sqlly_core::SecretProvider::InMemory,
                    key: String::new(),
                },
            ),
            executor: Arc::new(EightRows),
            session: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let limits = [RowLimit::default(), limit(5)];
            let specs = vec![spec(0), spec(1)];
            let (mut handle, driver, was_cut) = run_within(
                &limits,
                vec![Statement(None), Statement(None)],
                specs,
                "SELECT * FROM big".into(),
                16,
                2,
            );
            let mut kept = [0, 0];
            let read = async {
                while let Some(event) = handle.events.recv().await {
                    if let sqlly_services::MultiTargetEvent::Target {
                        target_index,
                        event: QueryEvent::Rows { rows, .. },
                    } = event
                    {
                        kept[target_index] += rows.len();
                    }
                }
            };
            futures::join!(driver, read);
            assert_eq!(kept, [8, 5]);
            assert!(was_cut.get().is_some());
        });
    }

    #[test]
    fn a_batch_that_fills_the_limit_exactly_does_not_hide_the_cut() {
        let mut hold = Hold::with(&limit(5));
        assert_eq!(hold.pass(&mut rows(5)), None);
        assert!(hold.pass(&mut rows(1)).is_some());
    }

    fn production() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "prod",
            "localhost",
            "sa",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.environment = sqlly_core::ConnectionEnvironment::Production;
        profile
    }

    /// A folder for a log, and a file in the place of one.
    fn logs() -> (tempfile::TempDir, audit_trail::Trail, audit_trail::Trail) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let good = audit_trail::Trail::new(dir.path().join("log"));
        (dir, good, audit_trail::Trail::new(file))
    }

    fn wanted(text: &str, trail: &audit_trail::Trail) -> Box<Wanted> {
        let mut wanted = Wanted::new(&production(), text);
        wanted.trail = Some(trail.clone());
        wanted
    }

    fn subjects(trail: &audit_trail::Trail) -> Vec<String> {
        let filter = audit_trail::export::Filter::default();
        let page = audit_trail::export::newest(trail, &filter, 20).unwrap();
        let entries = page.entries.into_iter().rev();
        entries.filter_map(|sealed| sealed.entry.subject).collect()
    }

    #[test]
    fn targets_that_never_ran_do_not_stay_started() {
        let (_dir, good, bad) = logs();
        let sql = "DELETE FROM big";
        let statements = [&good, &good, &bad].map(|log| Statement(Some(wanted(sql, log))));
        let specs = (0..3)
            .map(|target_index| sqlly_services::MultiTargetSpec {
                target_index,
                display_name: format!("target {target_index}"),
                profile: production(),
                executor: Arc::new(EightRows),
                session: None,
            })
            .collect();
        let limits = [
            RowLimit::default(),
            RowLimit::default(),
            RowLimit::default(),
        ];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (mut handle, driver, _) =
                run_within(&limits, statements.into(), specs, sql.into(), 16, 2);
            let read = async {
                while let Some(event) = handle.events.recv().await {
                    assert!(
                        !matches!(event, sqlly_services::MultiTargetEvent::Target { .. }),
                        "nothing may run"
                    );
                }
            };
            futures::join!(driver, read);
        });
        assert_eq!(subjects(&good), ["started", "started", "failed", "failed"]);
    }

    /// The run is stopped while this takes a statement, and it gives no answer.
    #[derive(Default)]
    struct Silent {
        stop: std::sync::OnceLock<Arc<std::sync::atomic::AtomicBool>>,
        sent: std::sync::atomic::AtomicUsize,
        running: std::sync::Mutex<Option<tokio::sync::mpsc::Sender<QueryEvent>>>,
    }

    #[async_trait::async_trait]
    impl sqlly_services::QueryExecutor for Silent {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            _: &str,
            _: usize,
        ) -> sqlly_core::StudioResult<sqlly_services::QueryHandle> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            self.stop.get().unwrap().store(true, Ordering::SeqCst);
            let (tx, events) = tokio::sync::mpsc::channel(8);
            *self.running.lock().unwrap() = Some(tx);
            Ok(sqlly_services::QueryHandle {
                task_id: "silent".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
            let running = self.running.lock().unwrap().take();
            if let Some(tx) = running {
                let _ = tx.send(QueryEvent::Cancelled).await;
            }
            Ok(())
        }
    }

    #[test]
    fn a_stopped_run_on_several_connections_is_recorded_as_it_ended() {
        use sqlly_services::{MultiTargetEvent, TargetOutcome};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let unknown = "ended, outcome not known";
        for (sql, before, wants) in [
            ("DELETE FROM big", true, vec!["started", "cancelled"]),
            (
                "DELETE FROM big",
                false,
                vec!["started", "started", unknown, "cancelled"],
            ),
            (
                "SELECT * FROM big",
                false,
                vec!["started", "started", "cancelled", "cancelled"],
            ),
        ] {
            let (_dir, good, _) = logs();
            let server = Arc::new(Silent::default());
            let statements = (0..2)
                .map(|_| Statement(Some(wanted(sql, &good))))
                .collect();
            let specs = (0..2)
                .map(|target_index| sqlly_services::MultiTargetSpec {
                    target_index,
                    display_name: format!("target {target_index}"),
                    profile: production(),
                    executor: server.clone(),
                    session: None,
                })
                .collect();
            let limits = [RowLimit::default(), RowLimit::default()];
            let (mut handle, driver, _) = run_within(&limits, statements, specs, sql.into(), 16, 1);
            server.stop.set(handle.stop.clone()).unwrap();
            handle.stop.store(before, Ordering::SeqCst);
            let mut ends = Vec::new();
            runtime.block_on(async {
                let read = async {
                    while let Some(event) = handle.events.recv().await {
                        if let MultiTargetEvent::TargetFinished { outcome, .. } = event {
                            ends.push(outcome);
                        }
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    futures::join!(driver, read)
                })
                .await
                .expect("stopped");
            });
            let first = if before {
                TargetOutcome::NotRun
            } else {
                TargetOutcome::Cancelled
            };
            assert_eq!(ends, [first, TargetOutcome::NotRun]);
            assert_eq!(server.sent.load(Ordering::SeqCst), usize::from(!before));
            assert_eq!(subjects(&good), wants, "{sql}");
        }
    }

    #[test]
    fn an_export_waits_for_its_entry_and_does_not_start_without_it() {
        let (_dir, good, bad) = logs();
        let admit = |export: TableExport| crate::tokio_handle().block_on(export.admit());
        let what = "database dump to /tmp/shop.sql";
        assert_eq!(admit(TableExport(Some(wanted(what, &good)))), Ok(()));
        assert_eq!(subjects(&good), [format!("started: {what}")]);
        let refused = admit(TableExport(Some(wanted(what, &bad)))).unwrap_err();
        assert!(!refused.contains(ERROR_HOLE), "{refused}");
        assert_eq!(admit(TableExport(None)), Ok(()));
    }

    #[test]
    fn a_proposals_keys_and_values_stay_out_of_the_log() {
        use sqlly_services::mcp::audit::{AuditApproval, AuditOutcome, AuditRecord};
        for (engine, sql) in [
            (sqlly_core::DatabaseType::Redis, "SET session:ann secret"),
            (sqlly_core::DatabaseType::Postgres, "SELECT $$secret$$"),
        ] {
            let mut profile = production();
            profile.database_type = engine;
            for approval in [AuditApproval::Approved, AuditApproval::Rejected] {
                let record = AuditRecord {
                    ts: chrono::Utc::now(),
                    tool: "proposal".into(),
                    connection_id: Some(profile.id.0),
                    connection_name: None,
                    database: None,
                    sql_hash: None,
                    sql_redacted: Some(sql.into()),
                    duration_ms: None,
                    rows: None,
                    outcome: AuditOutcome::Ok,
                    proposal_id: None,
                    approval: Some(approval),
                    note: None,
                    agent: None,
                };
                for on in [Some(&profile), None] {
                    let entry = proposal_entry(on, &record, Some(sql)).unwrap();
                    let line = serde_json::to_string(&entry).unwrap();
                    assert!(!line.contains("secret"), "{line}");
                    assert!(!line.contains("session:ann"), "{line}");
                }
            }
        }
    }

    #[test]
    fn a_run_without_an_end_is_not_logged_as_finished() {
        use HistoryOutcome::{Cancelled, Failed, Succeeded, Unknown};
        assert_eq!(known_outcome(Succeeded, true, false), Succeeded);
        assert_eq!(known_outcome(Succeeded, false, false), Unknown);
        assert_eq!(known_outcome(Failed, false, true), Failed);
        assert_eq!(known_outcome(Failed, false, false), Unknown);
        assert_eq!(known_outcome(Cancelled, false, false), Cancelled);
    }

    #[test]
    fn the_rows_of_a_run_are_counted_from_its_own_events() {
        let mut tally = RowTally::default();
        for event in [
            rows(8),
            rows(4),
            QueryEvent::RowsProgress {
                index: 0,
                rows_seen: 20,
            },
            QueryEvent::RowsProgress {
                index: 1,
                rows_seen: 3,
            },
            QueryEvent::Completed { elapsed_ms: 1 },
        ] {
            tally.note(&event);
        }
        assert_eq!(tally.total(), 23);
    }
}
