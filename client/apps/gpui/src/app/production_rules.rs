//! The Production rules where the app runs, exports and approves: the row
//! limit, refused table exports, and what goes on the audit trail. The rules
//! are [`sqlly_services::audit_trail::rules`]; the browser has neither them
//! nor a trail, so there every question here answers "no rule".

use std::cell::RefCell;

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
    run_within(&limits, specs, sql, row_buffer, max_concurrency)
}

/// [`run_targets`] with the row limit of each target.
fn run_within(
    limits: &[RowLimit],
    specs: Vec<sqlly_services::MultiTargetSpec>,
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
    let mut holds: Vec<Hold> = limits.iter().map(Hold::with).collect();
    let was_cut = Arc::new(std::sync::OnceLock::new());
    let cut_note = Arc::clone(&was_cut);
    let statements: Vec<Statement> = specs
        .iter()
        .map(|s| Statement::new(&s.profile, &sql))
        .collect();
    let executors: Vec<_> = specs.iter().map(|s| Arc::clone(&s.executor)).collect();
    let (handle, targets) =
        sqlly_services::run_multi_target(specs, sql, row_buffer, max_concurrency);
    let task_ids = Arc::clone(&handle.task_ids);
    let stop = Arc::clone(&handle.stop);
    let mut events = handle.events;
    let (tx, rx) = sqlly_services::multi_target_channel(row_buffer);

    let driver = async move {
        for statement in &statements {
            let Err(message) = statement.clone().admit().await else {
                continue;
            };
            for target_index in 0..statements.len() {
                let outcome = TargetOutcome::Failed {
                    message: message.clone(),
                };
                let failed = MultiTargetEvent::TargetFinished {
                    target_index,
                    outcome,
                };
                let _ = tx.send(failed).await;
            }
            let end = MultiTargetEvent::AllFinished {
                any_failed: true,
                any_cancelled: false,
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
                                TargetOutcome::Failed { .. } => HistoryOutcome::Failed,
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
pub(super) struct Statement(Option<Box<(ConnectionProfile, String, String)>>);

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
        Self(wanted.then(|| {
            let not_run =
                localization::format("workbench.audit_trail.not_run", &[("error", ERROR_HOLE)]);
            Box::new((profile.clone(), sql.to_string(), not_run))
        }))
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
        let not_run = self.0.as_ref().map(|s| s.2.clone()).unwrap_or_default();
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
            HistoryOutcome::Unknown => "ended",
        };
        self.record(how, rows).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn record(self, how: &'static str, rows: Option<u64>) -> Result<(), String> {
        let Some(statement) = self.0 else {
            return Ok(());
        };
        let write = crate::tokio_handle().spawn_blocking(move || {
            let (profile, sql, _) = *statement;
            let mut entry = AuditEntry::new(AuditAction::Query)
                .on(&profile)
                .sql(&sql, profile.database_type)
                .subject(how);
            entry.rows = rows;
            audit_trail::record(entry).map_err(|e| e.to_string())
        });
        write.await.unwrap_or_else(|e| Err(e.to_string()))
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

/// Record that data of whole tables (`what`) leaves `profile`, or refuse it
/// where the rules do.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn admit_export<V: 'static>(
    profile: &ConnectionProfile,
    what: &str,
    cx: &mut Context<V>,
    failed: impl FnOnce(&mut V, String, &mut Context<V>) + 'static,
) -> Result<(), String> {
    let refusal = table_export_refusal(profile);
    let action = if refusal.is_some() {
        AuditAction::Refusal
    } else {
        AuditAction::Export
    };
    let entry = AuditEntry::new(action).on(profile).subject(what);
    note(entry, cx, failed);
    refusal.map_or(Ok(()), Err)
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

/// A result written to the file at `path`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn saved_entry(path: &std::path::Path) -> AuditEntry {
    AuditEntry::new(AuditAction::Export).subject(format!("result to {}", path.display()))
}

/// Record a result written to `path`, off the UI thread.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn record_saved(path: &std::path::Path) -> Result<(), sqlly_core::DisplayMessage> {
    audit_trail::record(saved_entry(path)).map_err(|error| {
        localization::deferred(
            "workbench.audit_trail.not_recorded",
            &[("error", error.to_string())],
        )
    })
}

/// What the user decided about an agent's proposal. The record's own hash is
/// not a SHA-256, so it stays out.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn note_proposal(
    profile: Option<&ConnectionProfile>,
    record: &sqlly_services::mcp::audit::AuditRecord,
) {
    use sqlly_services::mcp::audit::AuditApproval;
    let action = match record.approval {
        Some(AuditApproval::Approved) => AuditAction::Approval,
        Some(AuditApproval::Rejected) => AuditAction::Refusal,
        Some(AuditApproval::Pending | AuditApproval::Expired | AuditApproval::Executed) | None => {
            return;
        }
    };
    let mut entry = AuditEntry::new(action);
    if let Some(profile) = profile {
        entry = entry.on(profile);
    }
    entry.connection_id = record.connection_id;
    entry.database = record.database.clone().or(entry.database);
    entry.sql_redacted = record.sql_redacted.clone();
    entry.reason = record.note.clone();
    entry.subject = record.proposal_id.map(|id| format!("agent proposal {id}"));
    crate::tokio_handle().spawn_blocking(move || {
        if let Err(error) = audit_trail::record(entry) {
            tracing::error!(%error, "a proposal decision is missing from the audit log");
        }
    });
}

/// Keep the copies of the log up to date while the app is open, once for all
/// windows.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn start_forwarding() {
    use sqlly_services::audit_trail::{Trail, forward};
    static STARTED: std::sync::Once = std::sync::Once::new();
    if cfg!(test) || !audit_trail::is_on() {
        return;
    }
    STARTED.call_once(|| {
        crate::tokio_handle().spawn(forward::run(
            Trail::default_location(),
            Arc::new(forward::KeyringSecrets),
        ));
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

    /// Record a result saved to a file.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn note_result_export(
        &mut self,
        label: &str,
        path: Option<&std::path::Path>,
        rows: u64,
        cx: &mut Context<Self>,
    ) {
        let subject = match path {
            Some(path) => format!("result to {}", path.display()),
            None => label.to_string(),
        };
        self.note_audit(
            AuditEntry::new(AuditAction::Export)
                .subject(subject)
                .rows(rows),
            cx,
        );
    }

    /// Whether data of whole tables (`what`) may leave `profile`. Both
    /// answers go on record; a refusal is shown.
    pub(super) fn admit_table_export(
        &mut self,
        profile: &ConnectionProfile,
        what: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let refusal = table_export_refusal(profile);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let action = if refusal.is_some() {
                AuditAction::Refusal
            } else {
                AuditAction::Export
            };
            self.note_audit(AuditEntry::new(action).on(profile).subject(what), cx);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = what;
        let Some(refusal) = refusal else {
            return true;
        };
        self.set_status(StatusLevel::Error, refusal);
        cx.notify();
        false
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
            let (mut handle, driver, was_cut) =
                run_within(&limits, specs, "SELECT * FROM big".into(), 16, 2);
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
}
