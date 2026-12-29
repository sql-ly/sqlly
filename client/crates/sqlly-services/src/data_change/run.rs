//! Runs an approved request in one transaction, or changes nothing.
//!
//! Order matters here. The rows are locked and read again, and must be the
//! rows that were reviewed. The approved text then runs as written. The row
//! count must match, and the rows read back must hold the reviewed values.
//! The previous values reach the disk before the commit, so a change is never
//! kept without its undo.
//!
//! What is reported has to be known, not assumed. A run counts as rolled back
//! without a further look only when the statement was never sent, when the
//! transaction was still the marked one at that point, or on an engine where
//! nothing but SQLLY can commit. In every other case the rows are read again
//! under a lock on a new connection. If they are neither the old nor the new
//! ones, or cannot be read, the run is recorded as unknown.

use std::collections::HashMap;
use std::path::PathBuf;

use sqlly_core::{ConnectionKind, ConnectionProfile, DisplayMessage};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::catalog;
use super::dialect::stored_as;
use super::identity::{Identity, People};
use super::marker::Marker;
use super::masks::Masks;
use super::preview::{Plan, Step, plan_statement, read_by_key, target, would_change};
use super::request::{
    ApprovalState, Cell, Change, ChangeRequest, EffectKind, EffectRow, Receipt, Warning, address,
};
use super::server_hidden::RowPolicy;
use super::session::{
    ChangeSession, Connector, Mark, ProfileConnector, begin_write_sql, commit_sql, is_closed,
    is_ours, mark, no_transaction, recorded_end, rollback_sql,
};
use super::statement::parse_change;
use super::store::{ChangeStore, HistoryEntry, HistoryEvent, RunImages, entry};
use super::undo::plan_restore;
use super::{ChangeError, ChangeResult, refuse};

/// How long a commit, or the rollback after it, may stay unanswered.
const ANSWER_SECONDS: std::time::Duration = std::time::Duration::from_secs(60);

/// Where the previous values go.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UndoCopy {
    /// Encrypted on this computer, under a key in the credential store.
    #[default]
    Encrypted,
    /// A readable file at a path the person chose, for machines without a
    /// credential store.
    File(PathBuf),
}

pub struct RunContext<'a> {
    pub store: &'a ChangeStore,
    pub people: &'a People,
    pub me: Option<&'a Identity>,
    /// The connection's policy asks for a second person, whatever the
    /// request says.
    pub require_second_person: bool,
    /// Who is running it, for the history.
    pub ran_by: String,
    pub undo_copy: UndoCopy,
    /// For an undo from a file instead of this computer's records.
    pub restore_from: Option<RunImages>,
    /// Keeps stored values out of errors, the history and plain files.
    pub masks: Masks,
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    Committed,
    /// The change of this run was not kept; says why. A trigger may still
    /// have written something of its own.
    RolledBack(ChangeError),
    /// Nothing shows for certain whether it was kept.
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunReport {
    pub run: Uuid,
    pub outcome: RunOutcome,
    pub rows: u64,
    /// Columns that changed although the request did not set them, usually by
    /// a trigger. Undo leaves these alone.
    pub also_changed: Vec<String>,
    /// What went wrong in a run that was kept all the same, or whose outcome
    /// is unknown.
    pub problem: Option<ChangeError>,
    /// For the request file, when the person running it has a signing key.
    pub receipt: Option<Receipt>,
}

/// Runs `request` on `profile`. `profile` must carry the policy in force now,
/// inherited settings and unlocks included.
pub async fn run(
    profile: &ConnectionProfile,
    request: &ChangeRequest,
    mut context: RunContext<'_>,
) -> ChangeResult<RunReport> {
    super::check_connection(profile)?;
    super::check_write_policy(profile)?;
    context.require_second_person |= profile.require_approved_changes;
    let connector = ProfileConnector(profile.clone());
    run_on(&connector, &address(profile), request, &context).await
}

/// The part of [`run`] after the connection's own policy was checked.
/// An `Err` means nothing was started; a started run always returns a report.
pub(crate) async fn run_on(
    connector: &dyn Connector,
    address: &str,
    request: &ChangeRequest,
    context: &RunContext<'_>,
) -> ChangeResult<RunReport> {
    context.masks.check_known(&request.body.change)?;
    let state =
        request.check_runnable(context.require_second_person, context.people, context.me)?;
    let approver = match state {
        ApprovalState::Approved { name, .. } => Some(name),
        _ => None,
    };
    let _lock = context.store.lock_for_run()?;
    context.store.check_not_run(request)?;
    if context.undo_copy == UndoCopy::Encrypted {
        context.store.check_key()?;
    }
    if let UndoCopy::File(path) = &context.undo_copy
        && path.exists()
    {
        return Err(refuse(
            "services.data_change.errors.undo_file_exists",
            "The undo file already exists. Choose a new name so an earlier one is not lost",
        ));
    }

    let effect = &request.body.effect;
    if matches!(context.undo_copy, UndoCopy::File(_)) {
        // Checked again on what is written; this one is before any change.
        context.masks.check_request(&request.body)?;
    }
    let statement = match &request.body.change {
        Change::Statement { sql } => sql.as_str(),
        Change::Restore { .. } => "",
    };
    let keys = (&request.body.target, effect.key_columns.as_slice());
    let safe = |error| context.masks.error(error, statement, Some(keys));

    let run = Uuid::new_v4();
    let entry = entry(request, run, &context.ran_by, approver);
    // Connecting can take a minute, and nothing has been sent until it is done.
    let opened = tokio::select! {
        biased;
        () = context.cancel.cancelled() => None,
        opened = connector.open() => Some(opened?),
    };
    let Some(mut session) = opened else {
        return rolled_back(context.store, entry, safe(cancelled()), request);
    };
    let db = session.database_type();

    let mut sent = Sent::default();
    let worked = tokio::select! {
        biased;
        () = context.cancel.cancelled() => Err(cancelled()),
        worked = change_rows(session.as_mut(), address, request, context, run, &mut sent) => worked,
    };
    // `ended` holds the reason when something else ended the transaction. That
    // may have kept the change, so the rows have to be looked at.
    let (images, also_changed, ended) = match (worked, sent.images) {
        (Ok((images, also)), _) => (images, also, None),
        (Err(error), Some(images)) if !still_ours(session.as_mut(), &sent.mark).await => {
            (images, Vec::new(), Some(error))
        }
        (Err(error), _) => {
            return roll_back(session, context.store, entry, safe(error), request).await;
        }
    };

    // From here to the commit nothing may be interrupted.
    let recorded = match &context.undo_copy {
        UndoCopy::Encrypted => context.store.save_images(&images),
        UndoCopy::File(path) => context
            .masks
            .check_images(&images)
            .and_then(|()| images.write_plain(path)),
    }
    .and_then(|()| context.store.append(entry.clone()));
    if let Err(error) = recorded {
        if ended.is_none() {
            discard_images(context, run);
            return roll_back(session, context.store, entry, safe(error), request).await;
        }
        tracing::error!("change history could not be written: {error}");
    }

    let committed = if let Some(error) = ended {
        Err(error)
    } else {
        match tokio::time::timeout(ANSWER_SECONDS, session.batch(commit_sql(db))).await {
            Ok(Ok(())) if is_closed(session.as_mut()).await => Ok(()),
            Ok(Ok(())) => Err(no_transaction()),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err(ChangeError::from(sqlly_core::StudioError::QueryExecution(
                "the database did not answer the commit".into(),
            ))),
        }
    };
    let mut problem = None;
    let mut entry = entry;
    let mut open = None;
    let outcome = match committed {
        Ok(()) => {
            open = Some(session);
            RunOutcome::Committed
        }
        Err(error) => {
            // Ends the transaction if the server is still there, so the
            // probe below does not wait on our own locks.
            let rollback = session.batch(rollback_sql(db));
            let ended = tokio::time::timeout(ANSWER_SECONDS, rollback).await;
            // Only the session of the run can say this, so before it is gone.
            let proof = match &sent.marker {
                Some(marker) if matches!(ended, Ok(Ok(()))) => {
                    let look = marker.was_committed(session.as_mut());
                    tokio::time::timeout(ANSWER_SECONDS, look)
                        .await
                        .unwrap_or_default()
                }
                _ => None,
            };
            if matches!(ended, Ok(Ok(()))) {
                Marker::clear(session.as_mut(), run).await;
            }
            drop(session);
            let found = probe(connector, &images, &sent.mark).await;
            entry.ended = proof.or(found.record);
            entry.contradicted = contradicts(proof, found.record);
            let error = safe(error);
            match settled(found.rows, proof, found.record) {
                Some(true) => {
                    problem = Some(error);
                    RunOutcome::Committed
                }
                Some(false) => RunOutcome::RolledBack(error),
                None => {
                    problem = Some(error);
                    RunOutcome::Unknown
                }
            }
        }
    };
    let recorded = record(
        context.store,
        entry,
        &outcome,
        &also_changed,
        problem.as_ref(),
    );
    // Only now, since it may take a moment and the outcome is certain.
    if let Some(mut session) = open {
        Marker::clear(session.as_mut(), run).await;
    }
    // Without the last line the run counts as open, and checking it again needs
    // the recorded values.
    if recorded && matches!(outcome, RunOutcome::RolledBack(_)) {
        discard_images(context, run);
    }
    let receipt = match outcome {
        RunOutcome::RolledBack(_) => None,
        _ => context.me.and_then(|me| {
            request
                .receipt(me, run, outcome == RunOutcome::Committed)
                .ok()
        }),
    };
    Ok(RunReport {
        run,
        outcome,
        rows: request.body.effect.row_count,
        also_changed,
        problem,
        receipt,
    })
}

/// Nothing was kept, so there is nothing to undo. The file is this run's own:
/// an existing one was refused at the start.
fn discard_images(context: &RunContext<'_>, run: Uuid) {
    match &context.undo_copy {
        UndoCopy::Encrypted => {
            let _ = context.store.delete_images(run);
        }
        UndoCopy::File(path) => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// What is known about a run once its first statement may have been sent.
#[derive(Default)]
struct Sent {
    mark: Option<Mark>,
    marker: Option<Marker>,
    /// Set just before the first statement, where someone else could commit it.
    images: Option<RunImages>,
}

/// Whether the change was kept, from what the `rows` say and how the
/// transaction ended: `proof` is from the run's own session, `record` is what
/// was found later. Where the rows leave it open, only the proof of a rollback
/// settles it: after a commit the rows are no longer what was reviewed, and a
/// record alone can be about another transaction with the same number. Where
/// any two say the opposite, nothing is certain.
pub(super) fn settled(
    rows: Option<bool>,
    proof: Option<bool>,
    record: Option<bool>,
) -> Option<bool> {
    let kept = rows.or(proof.filter(|committed| !committed))?;
    [rows, proof, record]
        .into_iter()
        .flatten()
        .all(|other| other == kept)
        .then_some(kept)
}

/// Whether the run's own session and the server's record say the opposite.
fn contradicts(proof: Option<bool>, record: Option<bool>) -> bool {
    matches!((proof, record), (Some(one), Some(other)) if one != other)
}

async fn still_ours(session: &mut dyn ChangeSession, mark: &Option<Mark>) -> bool {
    let Some(mark) = mark else { return false };
    tokio::time::timeout(ANSWER_SECONDS, is_ours(session, mark))
        .await
        .unwrap_or(false)
}

fn cancelled() -> ChangeError {
    refuse(
        "services.data_change.errors.cancelled",
        "Stopped before anything was committed",
    )
}

async fn roll_back(
    mut session: Box<dyn ChangeSession>,
    store: &ChangeStore,
    entry: HistoryEntry,
    error: ChangeError,
    request: &ChangeRequest,
) -> ChangeResult<RunReport> {
    let rollback = rollback_sql(session.database_type());
    // Best effort: dropping the only connection ends the transaction too.
    let wait = std::time::Duration::from_secs(5);
    let ended = tokio::time::timeout(wait, session.batch(rollback)).await;
    let run = entry.run;
    // One that did not answer may still hold its locks. It is dropped before
    // the history is written, which can take a while on a slow disk.
    let open = matches!(ended, Ok(Ok(()))).then_some(session);
    let report = rolled_back(store, entry, error, request);
    if let Some(mut session) = open {
        Marker::clear(session.as_mut(), run).await;
    }
    report
}

/// Records and reports a run that changed nothing.
fn rolled_back(
    store: &ChangeStore,
    entry: HistoryEntry,
    error: ChangeError,
    request: &ChangeRequest,
) -> ChangeResult<RunReport> {
    let run = entry.run;
    let outcome = RunOutcome::RolledBack(error);
    record(store, entry, &outcome, &[], None);
    Ok(RunReport {
        run,
        outcome,
        rows: request.body.effect.row_count,
        also_changed: Vec::new(),
        problem: None,
        receipt: None,
    })
}

/// Writes the final event. A failure here cannot change what the database
/// did; the run then shows as unanswered and can be checked again. Returns
/// whether it was written.
fn record(
    store: &ChangeStore,
    mut entry: HistoryEntry,
    outcome: &RunOutcome,
    also: &[String],
    problem: Option<&ChangeError>,
) -> bool {
    let (event, detail) = match outcome {
        RunOutcome::Committed => (
            HistoryEvent::Committed,
            (!also.is_empty()).then(|| format!("Also changed: {}", also.join(", "))),
        ),
        RunOutcome::RolledBack(error) => (HistoryEvent::RolledBack, Some(error.to_string())),
        RunOutcome::Unknown => (HistoryEvent::Unknown, None),
    };
    let detail: Vec<String> = detail
        .into_iter()
        .chain(problem.map(ToString::to_string))
        .collect();
    entry.event = event;
    entry.detail = detail.join(". ");
    entry.at = super::request::now();
    let written = store.append(entry);
    if let Err(error) = &written {
        tracing::error!("change history could not be written: {error}");
    }
    written.is_ok()
}

/// Runs the statements, and stops as soon as one of them did something else
/// than was approved.
async fn run_steps(
    session: &mut dyn ChangeSession,
    steps: &[Step],
    own: &Mark,
) -> ChangeResult<()> {
    for step in steps {
        let changed = session.execute(&step.sql).await?;
        if changed != step.expected {
            return Err(refuse(
                "services.data_change.errors.row_count",
                format!(
                    "The statement changed {changed} rows, but {} were approved",
                    step.expected
                ),
            )
            .with_arg("changed", changed.to_string())
            .with_arg("expected", step.expected.to_string()));
        }
        // On SQL Server a trigger can end the transaction and begin another.
        // Whatever the next statement wrote there would not be part of this run.
        if steps.len() > 1 && matches!(own, Mark::Lock(_)) && !is_ours(session, own).await {
            return Err(no_transaction());
        }
    }
    Ok(())
}

/// Everything between BEGIN and COMMIT.
async fn change_rows(
    session: &mut dyn ChangeSession,
    address: &str,
    request: &ChangeRequest,
    context: &RunContext<'_>,
    run: Uuid,
    sent: &mut Sent,
) -> ChangeResult<(RunImages, Vec<String>)> {
    let db = session.database_type();
    let body = &request.body;
    let (database, server_id) = catalog::identity(session).await?;
    let marker = Marker::prepare(session, run).await;
    session.batch(begin_write_sql(db)).await?;
    sent.marker = Marker::place(marker, session).await?;
    let own = mark(session).await?;
    sent.mark = Some(own.clone());

    let plan = match &body.change {
        Change::Statement { sql } => {
            let statement = parse_change(db, sql)?;
            if statement.sql != *sql {
                return Err(drifted());
            }
            plan_statement(session, &statement, true).await?
        }
        Change::Restore {
            of, run, undoes, ..
        } => {
            let images = match &context.restore_from {
                Some(images) => images.clone(),
                None => context.store.images(*run)?,
            };
            if images.run != *run || images.request != *of || images.kind != (*undoes).into() {
                return Err(other_images());
            }
            plan_restore(session, &images, server_id.as_deref(), true).await?
        }
    };

    let here = target(db, address, database, server_id, &plan.shape);
    body.target.check_same(&here)?;
    compare(&plan, request)?;

    let hidden = context
        .masks
        .hidden_names(&body.change, &body.target, &body.effect);
    let images = |plan: &Plan, rows| RunImages {
        run,
        request: body.id,
        target: body.target.clone(),
        kind: plan.kind,
        key_columns: plan.shape.key.clone(),
        columns: plan.columns.clone(),
        changed: plan.changed.clone(),
        sources: plan.sources.clone(),
        hidden: Some(hidden.clone()),
        rows,
    };
    if db.connection_kind() == ConnectionKind::Tds {
        // Any trigger the statement reaches, here or behind a foreign key, can
        // commit through a procedure it calls.
        sent.images = Some(images(&plan, plan.rows.clone()));
    }

    if let Some(sql) = &plan.before {
        session.batch(sql).await?;
    }
    run_steps(session, &plan.steps, &own).await?;
    if let Some(sql) = &plan.after {
        session.batch(sql).await?;
    }
    if db.connection_kind() == ConnectionKind::PostgresWire
        && db != sqlly_core::DatabaseType::CockroachDb
    {
        // Deferred triggers and constraints act now, where they can be seen.
        session.batch("SET CONSTRAINTS ALL IMMEDIATE").await?;
    }
    let (rows, also_changed) = verify(session, &plan).await?;
    if !is_ours(session, &own).await {
        // Whatever ended it, only the rows can tell what was kept.
        sent.images = Some(images(&plan, rows));
        return Err(no_transaction());
    }
    Ok((images(&plan, rows), also_changed))
}

fn other_images() -> ChangeError {
    refuse(
        "services.data_change.errors.other_images",
        "These recorded values belong to another run",
    )
}

fn drifted() -> ChangeError {
    refuse(
        "services.data_change.errors.drifted",
        "The data changed since this was reviewed, so the approval no longer matches. Preview it again",
    )
}

/// The change worked out now must be the change that was approved.
fn compare(plan: &Plan, request: &ChangeRequest) -> ChangeResult<()> {
    let approved = &request.body.effect;
    let found = plan.rows.len() as u64;
    if found != approved.row_count {
        return Err(refuse(
            "services.data_change.errors.rows_now",
            format!(
                "{found} rows match now, but {} were approved",
                approved.row_count
            ),
        )
        .with_arg("found", found.to_string())
        .with_arg("expected", approved.row_count.to_string()));
    }
    let now = plan.effect(&approved.hidden);
    let same = now.kind == approved.kind
        && now.key_columns == approved.key_columns
        && now.columns == approved.columns
        && now.changed == approved.changed
        && now.before_digest == approved.before_digest
        && now.after_digest == approved.after_digest
        && now.hidden == approved.hidden
        && now.rows.len() == approved.rows.len()
        // The rows the reviewer looked at, cell by cell, except values that
        // are only decided when the change runs.
        && now.rows.iter().zip(&approved.rows).all(|(a, b)| {
            a.key == b.key && a.before == b.before && same_after(plan, a, b)
        });
    if !same {
        return Err(drifted());
    }
    if now.warnings != approved.warnings {
        return Err(refuse(
            "services.data_change.errors.other_warnings",
            "The rows are as reviewed, but the warnings are not. This login or connection may see or do something else, or a trigger or a linked table changed. Preview the change again",
        ));
    }
    Ok(())
}

fn same_after(plan: &Plan, a: &EffectRow, b: &EffectRow) -> bool {
    match (&a.after, &b.after) {
        (None, None) => true,
        (Some(a), Some(b)) if a.len() == b.len() => plan
            .columns
            .iter()
            .zip(a.iter().zip(b))
            .all(|(c, (a, b))| a == b || plan.undecided(&c.name)),
        _ => false,
    }
}

fn unexpected() -> ChangeError {
    refuse(
        "services.data_change.errors.rows_unexpected",
        "After the statement ran, the rows were not in the reviewed state",
    )
}

/// Reads the rows back and checks what was really stored.
async fn verify(
    session: &mut dyn ChangeSession,
    plan: &Plan,
) -> ChangeResult<(Vec<EffectRow>, Vec<String>)> {
    let keys: Vec<Vec<Cell>> = plan.rows.iter().map(|r| r.key.clone()).collect();
    let stored: HashMap<Vec<Cell>, Vec<Cell>> =
        read_by_key(session, &plan.shape, &plan.columns, &keys, false)
            .await?
            .into_iter()
            .collect();
    let mut also = std::collections::BTreeSet::new();
    let mut rows = Vec::with_capacity(plan.rows.len());
    for row in &plan.rows {
        let after = stored.get(&row.key).cloned();
        match (&row.after, &after) {
            (None, None) => {}
            (Some(wanted), Some(found)) => {
                // The filter could have picked other rows this time, with the
                // same count. So each of ours must have moved: every one that
                // was going to, and with such a filter every one there is.
                let moved = row.before.as_ref().is_none_or(|before| {
                    plan.columns
                        .iter()
                        .enumerate()
                        .any(|(i, c)| plan.changed.contains(&c.name) && before[i] != found[i])
                });
                if plan.filter_decided_at_run && !moved {
                    return Err(unexpected());
                }
                for (i, column) in plan.columns.iter().enumerate() {
                    if plan.undecided(&column.name)
                        || stored_as(session.database_type(), column, &wanted[i], &found[i])
                    {
                        continue;
                    }
                    let set_by_us =
                        plan.kind == EffectKind::Insert || plan.changed.contains(&column.name);
                    if set_by_us {
                        return Err(refuse(
                            "services.data_change.errors.stored_differently",
                            format!(
                                "The database stored something other than the reviewed value in {}, for example because of a trigger or a type conversion",
                                column.name
                            ),
                        )
                        .with_arg("column", column.name.clone()));
                    }
                    also.insert(column.name.clone());
                }
                // A value that is only decided at run time says nothing above.
                if !moved && would_change(session.database_type(), plan, row) {
                    return Err(unexpected());
                }
            }
            _ => {
                return Err(unexpected());
            }
        }
        rows.push(EffectRow {
            key: row.key.clone(),
            before: row.before.clone(),
            after,
        });
    }
    Ok((rows, also.into_iter().collect()))
}

/// What a new session finds after the end of a run.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Found {
    /// Whether the change is there (`true`) or the old rows are (`false`).
    /// `None` if neither, or if nothing can be said.
    pub rows: Option<bool>,
    /// What the server recorded: whether the transaction was committed.
    pub record: Option<bool>,
}

/// Looks for the change on a new session. The read takes the same locks, so it
/// waits for a transaction still in progress. That every key can be looked up
/// was checked before the statement ran, so a missing row is really missing.
pub(super) async fn probe(
    connector: &dyn Connector,
    images: &RunImages,
    mark: &Option<Mark>,
) -> Found {
    // Give a restarting server a moment.
    for pause in if cfg!(test) { [0, 0, 0] } else { [0, 2, 5] } {
        tokio::time::sleep(std::time::Duration::from_secs(pause)).await;
        if let Ok(mut session) = connector.open().await {
            // Behind one address another server can answer, such as a replica
            // that has not heard of the change yet.
            match catalog::identity(session.as_mut()).await {
                Ok((database, server))
                    if database == images.target.database && server == images.target.server_id => {}
                Ok(_) => return Found::default(),
                Err(_) => continue,
            }
            let answer = rows_state(session.as_mut(), images).await;
            let _ = session.batch(rollback_sql(session.database_type())).await;
            let Ok(rows) = answer else { continue };
            let record = match mark {
                Some(Mark::Number(number)) => recorded_end(session.as_mut(), number).await,
                _ => None,
            };
            return Found { rows, record };
        }
    }
    Found::default()
}

async fn rows_state(
    session: &mut dyn ChangeSession,
    images: &RunImages,
) -> ChangeResult<Option<bool>> {
    let db = session.database_type();
    session.batch(begin_write_sql(db)).await?;
    if images.kind == EffectKind::Insert
        && db.connection_kind() == ConnectionKind::PostgresWire
        && db != sqlly_core::DatabaseType::CockroachDb
    {
        // Rows still being inserted cannot be seen or waited for one by one.
        // The table lock waits for whoever is inserting them.
        let table = format!(
            "{}.{}",
            db.quote_identifier(&images.target.schema),
            db.quote_identifier(&images.target.table)
        );
        session
            .batch(&format!("LOCK TABLE {table} IN SHARE MODE"))
            .await?;
    }
    let shape = catalog::load(
        session,
        &[images.target.schema.clone(), images.target.table.clone()],
    )
    .await?;
    let keys: Vec<Vec<Cell>> = images.rows.iter().map(|r| r.key.clone()).collect();
    let now: HashMap<Vec<Cell>, Vec<Cell>> =
        read_by_key(session, &shape, &images.columns, &keys, true)
            .await?
            .into_iter()
            .collect();
    let all = |pick: fn(&EffectRow) -> &Option<Vec<Cell>>| {
        images
            .rows
            .iter()
            .all(|row| now.get(&row.key) == pick(row).as_ref())
    };
    let (is_after, is_before) = (all(|r| &r.after), all(|r| &r.before));
    Ok(what_was_kept(
        images.kind,
        shape.row_policy,
        is_after,
        is_before,
    ))
}

/// `after` and `before` say which of the two the rows match. Where a policy
/// can hide rows, one that is not found may still be there.
fn what_was_kept(kind: EffectKind, policy: RowPolicy, after: bool, before: bool) -> Option<bool> {
    let kept = match (after, before) {
        (true, false) => true,
        (false, true) => false,
        _ => return None,
    };
    let from_absence = match kind {
        EffectKind::Delete => kept,
        EffectKind::Insert => !kept,
        EffectKind::Update => false,
    };
    (!from_absence || policy == RowPolicy::None).then_some(kept)
}

/// Looks again at a run whose outcome was not known, and records the answer.
/// `recorded` holds its values when they were kept in a file.
pub async fn settle(
    profile: &ConnectionProfile,
    store: &ChangeStore,
    run: Uuid,
    recorded: Option<RunImages>,
) -> ChangeResult<RunOutcome> {
    super::check_connection(profile)?;
    settle_on(
        &ProfileConnector(profile.clone()),
        &address(profile),
        store,
        run,
        recorded,
    )
    .await
}

pub(crate) async fn settle_on(
    connector: &dyn Connector,
    address: &str,
    store: &ChangeStore,
    run: Uuid,
    recorded: Option<RunImages>,
) -> ChangeResult<RunOutcome> {
    let _lock = store.lock_for_run()?;
    let last = store
        .runs()?
        .into_iter()
        .find(|r| r.last.run == run)
        .map(|r| r.last)
        .ok_or_else(|| {
            refuse(
                "services.data_change.errors.no_run",
                "There is no such run in the history",
            )
        })?;
    match last.event {
        HistoryEvent::Committed => return Ok(RunOutcome::Committed),
        HistoryEvent::RolledBack => {
            return Ok(RunOutcome::RolledBack(ChangeError(DisplayMessage::raw(
                last.detail,
            ))));
        }
        HistoryEvent::Started | HistoryEvent::Unknown => {}
    }
    let images = match recorded {
        Some(images) => images,
        None => store.images(run)?,
    };
    if images.run != run || images.request != last.request {
        return Err(other_images());
    }
    let mut session = connector.open().await?;
    let db = session.database_type();
    let (database, server_id) = catalog::identity(session.as_mut()).await?;
    let mut here = images.target.clone();
    here.address = address.to_string();
    here.database = database;
    here.server_id = server_id;
    images.target.check_same(&here)?;
    let state = rows_state(session.as_mut(), &images).await;
    let _ = session.batch(rollback_sql(db)).await;
    // What the run itself was told still counts.
    let state = state?.filter(|_| !last.contradicted);
    let outcome = match settled(state, None, last.ended) {
        Some(true) => RunOutcome::Committed,
        Some(false) => RunOutcome::RolledBack(refuse(
            "services.data_change.errors.was_rolled_back",
            "The rows still hold their previous values, so the change was not kept",
        )),
        None => RunOutcome::Unknown,
    };
    if outcome != RunOutcome::Unknown {
        let said = Some(last.detail.clone()).filter(|said| !said.is_empty());
        let said = said.map(|said| ChangeError(DisplayMessage::raw(said)));
        record(store, last, &outcome, &[], said.as_ref());
    }
    Ok(outcome)
}

impl From<super::StatementKind> for EffectKind {
    fn from(kind: super::StatementKind) -> Self {
        match kind {
            super::StatementKind::Update => EffectKind::Update,
            super::StatementKind::Delete => EffectKind::Delete,
        }
    }
}

/// Whether a run of the request that was rolled back may have left something:
/// a trigger can write outside the transaction or after ending it.
pub fn trigger_may_write(warnings: &[Warning]) -> bool {
    warnings.iter().any(|w| {
        matches!(
            w,
            Warning::Trigger { .. } | Warning::HiddenTriggers | Warning::HiddenForeignKeys
        )
    })
}

/// The warnings that still matter in the history: what may have happened, or
/// may not have, outside the reviewed rows.
pub(super) fn lasting(warnings: &[Warning]) -> Vec<Warning> {
    let lasts = |w: &&Warning| {
        undo_limits(std::slice::from_ref(*w))
            || matches!(
                w,
                Warning::RowPolicy
                    | Warning::HiddenRowPolicies
                    | Warning::KeyChecksWereOff
                    | Warning::ReplicaRole
            )
    };
    warnings.iter().filter(lasts).cloned().collect()
}

/// Limits of undo for a request, for the reviewer.
pub fn undo_limits(warnings: &[Warning]) -> bool {
    warnings.iter().any(|w| {
        matches!(
            w,
            Warning::Trigger { .. }
                | Warning::HiddenTriggers
                | Warning::HiddenForeignKeys
                | Warning::Automatic { .. }
                | Warning::Cascade { .. }
                | Warning::NotRecorded { .. }
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proven_rollback_settles_only_what_the_rows_leave_open() {
        let (yes, no) = (Some(true), Some(false));
        for (rows, proof, record, kept) in [
            (None, no, None, no),
            (None, no, no, no),
            (None, no, yes, None),
            (None, yes, None, None),
            // Numbers can repeat after a restore, so a record is no proof.
            (None, None, no, None),
            (None, None, None, None),
            (yes, None, None, yes),
            (no, None, None, no),
            (yes, yes, yes, yes),
            (no, no, no, no),
            // Somebody else, or a trigger, made the change again or undid it.
            (yes, no, None, None),
            (no, yes, None, None),
            (yes, None, no, None),
            (no, None, yes, None),
        ] {
            let told = settled(rows, proof, record);
            assert_eq!(told, kept, "{rows:?} {proof:?} {record:?}");
        }
    }

    /// SQL Server, where the second of three rows ends the transaction.
    #[tokio::test]
    async fn no_row_is_sent_after_the_transaction_was_lost() {
        struct Server(Vec<String>);

        #[async_trait::async_trait]
        impl ChangeSession for Server {
            fn database_type(&self) -> sqlly_core::DatabaseType {
                sqlly_core::DatabaseType::SqlServer
            }
            async fn query(
                &mut self,
                _: &str,
                _: &[sqlly_core::SqlParam],
            ) -> sqlly_core::StudioResult<Vec<Vec<sqlly_core::CellValue>>> {
                let state = if self.0.len() < 2 {
                    "1 Exclusive"
                } else {
                    "1 NoLock"
                };
                Ok(vec![vec![sqlly_core::CellValue::String(state.into())]])
            }
            async fn execute(&mut self, sql: &str) -> sqlly_core::StudioResult<u64> {
                self.0.push(sql.to_string());
                Ok(1)
            }
            async fn batch(&mut self, _: &str) -> sqlly_core::StudioResult<()> {
                unreachable!()
            }
        }

        let steps = ["one", "two", "three"].map(|sql| Step {
            sql: sql.into(),
            expected: 1,
        });
        let mut server = Server(Vec::new());
        let stopped = run_steps(&mut server, &steps, &Mark::Lock("own".into())).await;
        assert_eq!(server.0, ["one", "two"]);
        assert_eq!(stopped, Err(no_transaction()));
    }

    #[test]
    fn triggers_out_of_sight_may_write_too() {
        let trigger = Warning::Trigger { name: "t".into() };
        assert!(trigger_may_write(&[trigger]));
        assert!(trigger_may_write(&[Warning::HiddenTriggers]));
        // A table out of sight can have triggers too.
        assert!(trigger_may_write(&[Warning::HiddenForeignKeys]));
        assert!(!trigger_may_write(&[Warning::RowPolicy]));
        assert!(!trigger_may_write(&[Warning::ServerChanged]));
    }

    #[test]
    fn a_row_that_a_policy_may_hide_is_not_taken_for_deleted() {
        use EffectKind::{Delete, Insert, Update};
        for policy in [RowPolicy::Active, RowPolicy::Unknown] {
            assert_eq!(what_was_kept(Delete, policy, true, false), None);
            assert_eq!(what_was_kept(Insert, policy, false, true), None);
            assert_eq!(what_was_kept(Delete, policy, false, true), Some(false));
            assert_eq!(what_was_kept(Insert, policy, true, false), Some(true));
            assert_eq!(what_was_kept(Update, policy, true, false), Some(true));
        }
        let none = RowPolicy::None;
        assert_eq!(what_was_kept(Delete, none, true, false), Some(true));
        assert_eq!(what_was_kept(Insert, none, false, true), Some(false));
        assert_eq!(what_was_kept(Delete, none, true, true), None);
    }
}
