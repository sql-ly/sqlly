//! One run of a job, from "is it due" to the last message. What touches a
//! database, a process or the network is behind [`Host`], so the order of
//! things here can be tested.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use tokio_util::sync::CancellationToken;

use super::alerts::{AlertConfig, NotificationKind, Severity, Signal, decide};
use super::condition::{Condition, Finding, judge};
use super::file::{Job, JobsFile, Missed, folder, output_path};
use super::params::{self, Resolved};
use super::store::{Outcome, Record, Sent, State, Store, Trigger, job_id};
use super::timing::{Breaker, due_between, next_after, retry_delays};
use super::{Task, consent, report};
use crate::audit_trail::{AuditAction, AuditEntry};
use crate::delivery::{Attachment, Channel, DeliveryError, Message};
use crate::tool_read::ToolTable;

/// A scheduled start this much before its time waits for it.
const EARLY: i64 = 30;
/// A scheduled start this much after its time was missed, not just slow.
const LATE: i64 = 300;
/// Largest exported file that is attached to a message.
const MAX_ATTACHMENT: u64 = 10 * 1024 * 1024;

/// What the job asks to be done.
pub struct Order<'a> {
    pub name: &'a str,
    pub job: &'a Job,
    pub params: &'a Resolved,
    pub folder: &'a Path,
    /// Where an export or dump goes.
    pub output: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct Work {
    /// As read. `hidden` says which columns must not leave as they are.
    pub table: Option<ToolTable>,
    pub hidden: Vec<bool>,
    pub rows: Option<u64>,
    pub output: Option<PathBuf>,
}

#[derive(Debug)]
pub enum Trouble {
    /// A rule said no; trying again does not help.
    Refused(String),
    Failed(String),
    /// It ran, and could not tell the answer.
    Unknown(String),
    Cancelled,
}

#[async_trait]
pub trait Host: Send + Sync {
    async fn work(&self, order: &Order<'_>, cancel: &CancellationToken) -> Result<Work, Trouble>;
    async fn deliver(&self, channel: &Channel, message: &Message) -> Result<(), DeliveryError>;
    fn audit(&self, entry: AuditEntry);
}

pub struct Start<'a> {
    pub file: &'a JobsFile,
    pub path: &'a Path,
    pub name: &'a str,
    /// `name=value` pairs that replace parameters of the file.
    pub given: &'a [(String, String)],
    pub trigger: Trigger,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    /// A scheduler looked, and no time of the job has come.
    NotDue,
    Ran(Record),
}

/// `now` on the job's own clock.
fn job_clock(job: &Job, now: DateTime<Utc>) -> NaiveDateTime {
    let tz = job
        .schedule
        .as_ref()
        .and_then(|s| s.tz.as_deref())
        .and_then(|tz| tz.parse::<chrono_tz::Tz>().ok());
    match tz {
        Some(tz) => now.with_timezone(&tz).naive_local(),
        None => now.with_timezone(&chrono::Local).naive_local(),
    }
}

fn record(start: &Start<'_>, started: DateTime<Utc>, outcome: Outcome) -> Record {
    Record {
        id: uuid::Uuid::new_v4().to_string(),
        job: start.name.to_string(),
        trigger: start.trigger,
        started,
        finished: Utc::now(),
        outcome,
        detail: None,
        rows: None,
        output: None,
        attempts: 0,
        missed: 0,
        after_interruption: false,
        deliveries: Vec::new(),
    }
}

/// The due time a scheduled start is for, and how many it stands in for.
fn due(
    store: &Store,
    start: &Start<'_>,
    job: &Job,
    state: &State,
    now: DateTime<Utc>,
) -> Result<Option<(DateTime<Utc>, u32)>, String> {
    let Some(schedule) = &job.schedule else {
        return Err(format!("job '{}' has no schedule", start.name));
    };
    // Times before the job was scheduled belong to an earlier schedule.
    let installed = store
        .find_installed(start.path, start.name)?
        .map(|entry| entry.at);
    let since = match state.evaluated_until.max(installed) {
        // The clock was wrong then; waiting for it would be for ever.
        Some(at) if at > now + chrono::Duration::days(1) => now - chrono::Duration::seconds(LATE),
        Some(at) => at,
        None => now - chrono::Duration::minutes(1),
    };
    Ok(due_between(
        &schedule.cron()?,
        schedule.tz.as_deref(),
        since,
        now,
    ))
}

/// Run a job now. An error means it could not even start: nothing ran and
/// nothing was sent.
pub async fn run(
    host: &dyn Host,
    store: &Store,
    start: &Start<'_>,
    cancel: &CancellationToken,
) -> Result<Answer, String> {
    let job = start.file.job(start.name)?;
    let id = job_id(start.path, start.name);
    let scheduled = start.trigger == Trigger::Scheduled;
    let mut now = Utc::now();
    if scheduled && due(store, start, job, &store.state(&id)?, now)?.is_none() {
        let next = job
            .schedule
            .as_ref()
            .and_then(|schedule| next_after(&schedule.cron().ok()?, schedule.tz.as_deref(), now));
        match next.map(|next| next - now) {
            Some(wait) if wait <= chrono::Duration::seconds(EARLY) => {
                tokio::select! {
                    () = tokio::time::sleep(wait.to_std().unwrap_or_default()) => {}
                    () = cancel.cancelled() => return Ok(Answer::NotDue),
                }
                // Timers and the wall clock are not the same clock.
                now = Utc::now().max(now + wait);
            }
            _ => return Ok(Answer::NotDue),
        }
    }

    let last = |outcome: Outcome| -> Result<bool, String> {
        Ok(store
            .history(&id)?
            .last()
            .is_some_and(|record| record.outcome == outcome))
    };
    let Some(_lock) = store.lock(&id)? else {
        let mut skipped = record(start, now, Outcome::SkippedOverlap);
        skipped.detail = Some("another run of this job was still going".into());
        // A scheduler that looks every minute would say it every minute.
        if scheduled && !last(Outcome::SkippedOverlap)? {
            store.remember(&id, &skipped)?;
        }
        return Ok(Answer::Ran(skipped));
    };

    let mut state = store.state(&id)?;
    let interrupted = state.running_since.take();
    if let Some(since) = interrupted {
        let mut cut = record(start, since, Outcome::Interrupted);
        cut.detail = Some("the run stopped before it finished; what it did is not known".into());
        count(job, &cut, &mut state);
        // Told now: this run may be cut off like the one before it.
        let nothing = (Work::default(), Resolved::default());
        tell(
            host, start, job, &nothing.0, &nothing.1, &mut state, &mut cut,
        )
        .await;
        store.save_state(&id, &state)?;
        store.remember(&id, &cut)?;
    }
    let mut missed = 0;
    if scheduled {
        let Some((at, count)) = due(store, start, job, &state, now)? else {
            store.save_state(&id, &state)?;
            return Ok(Answer::NotDue);
        };
        missed = count - 1;
        // Handled from here on, so a crash never repeats the work.
        state.evaluated_until = Some(now);
        let skip = if state.paused {
            Some((
                Outcome::SkippedPaused,
                "paused after repeated failures; run it by hand to resume".to_string(),
            ))
        } else if now - at > chrono::Duration::seconds(LATE)
            && job
                .schedule
                .as_ref()
                .is_some_and(|s| s.missed == Missed::Skip)
        {
            Some((
                Outcome::SkippedMissed,
                format!("{count} scheduled times passed while this computer was off or asleep"),
            ))
        } else {
            None
        };
        if let Some((outcome, why)) = skip {
            store.save_state(&id, &state)?;
            let mut skipped = record(start, now, outcome);
            skipped.detail = Some(why);
            if outcome != Outcome::SkippedPaused || !last(outcome)? {
                store.remember(&id, &skipped)?;
            }
            return Ok(Answer::Ran(skipped));
        }
    }
    state.running_since = Some(now);
    store.save_state(&id, &state)?;

    let mut done = record(start, now, Outcome::Done);
    done.missed = missed;
    done.after_interruption = interrupted.is_some();
    let result = attempt(host, store, start, job, now, &mut done, cancel).await;
    let (work, params) = finish_work(host, start, job, now, result, &mut state, &mut done);

    if done.outcome != Outcome::Cancelled {
        count(job, &done, &mut state);
        tell(host, start, job, &work, &params, &mut state, &mut done).await;
    }
    state.running_since = None;
    done.finished = Utc::now();
    store.save_state(&id, &state)?;
    store.remember(&id, &done)?;
    Ok(Answer::Ran(done))
}

/// Count a failure, or start again from none, and pause the job at its limit.
fn count(job: &Job, record: &Record, state: &mut State) {
    let (breaker, _) = Breaker {
        consecutive_failures: state.consecutive_failures,
        open: state.paused,
    }
    .after(!record.outcome.is_failure(), job.pause_after);
    state.consecutive_failures = breaker.consecutive_failures;
    state.paused = breaker.open;
}

/// The consent, the parameters and the work, with its retries and its time
/// limit.
async fn attempt(
    host: &dyn Host,
    store: &Store,
    start: &Start<'_>,
    job: &Job,
    now: DateTime<Utc>,
    done: &mut Record,
    cancel: &CancellationToken,
) -> (Resolved, Result<Work, Trouble>) {
    let folder = folder(start.path);
    let refusal = consent::refusal(job, folder).and_then(|refusal| {
        if refusal.is_some() || start.trigger != Trigger::Scheduled {
            return Ok(refusal);
        }
        let entry = store.find_installed(start.path, start.name)?;
        consent::unaccepted(start.file, job, folder, entry.as_ref())
    });
    match refusal {
        Ok(None) => {}
        Ok(Some(why)) => return (Resolved::default(), Err(Trouble::Refused(why))),
        Err(e) => return (Resolved::default(), Err(Trouble::Failed(e))),
    }

    let clock = job_clock(job, now);
    let resolving = {
        let (params, given) = (job.params.clone(), start.given.to_vec());
        let folder = folder.to_path_buf();
        // The credential store can wait for the user.
        tokio::task::spawn_blocking(move || params::resolve(&params, &given, &folder, clock))
    };
    let params = match resolving.await {
        Ok(Ok(params)) => params,
        Ok(Err(e)) => return (Resolved::default(), Err(Trouble::Failed(e))),
        Err(e) => return (Resolved::default(), Err(Trouble::Failed(e.to_string()))),
    };
    let output = match &job.task {
        Task::Export { output, .. } | Task::Dump { output, .. } => {
            Some(output_path(output, folder, start.name, clock))
        }
        Task::Query { .. } | Task::SqlFile { .. } | Task::Command { .. } => None,
    };
    let order = Order {
        name: start.name,
        job,
        params: &params,
        folder,
        output,
    };
    let mut delays = if job.task.changes() {
        // Half of it may have happened.
        Vec::new()
    } else {
        retry_delays(job.retry)
    }
    .into_iter();
    let result = loop {
        done.attempts += 1;
        let result = limited(host, &order, job.timeout_seconds, cancel).await;
        if matches!(result, Err(Trouble::Failed(_) | Trouble::Unknown(_)))
            && let Some(delay) = delays.next()
        {
            let stopped = tokio::select! {
                () = tokio::time::sleep(delay) => false,
                () = cancel.cancelled() => true,
            };
            if stopped {
                break Err(Trouble::Cancelled);
            }
            continue;
        }
        break result;
    };
    (params, result)
}

async fn limited(
    host: &dyn Host,
    order: &Order<'_>,
    seconds: u64,
    cancel: &CancellationToken,
) -> Result<Work, Trouble> {
    let token = cancel.child_token();
    let mut work = host.work(order, &token);
    tokio::select! {
        result = &mut work => {
            return match result {
                // Nobody here asked for it, so it is not passed over in silence.
                Err(Trouble::Cancelled) if !cancel.is_cancelled() => {
                    Err(Trouble::Failed("the server cancelled the work".into()))
                }
                result => result,
            };
        }
        () = tokio::time::sleep(Duration::from_secs(seconds)) => {}
    }
    token.cancel();
    // Give the server's own cancel a moment, then let go.
    let _ = tokio::time::timeout(Duration::from_secs(10), &mut work).await;
    Err(Trouble::Failed(format!(
        "stopped after {seconds} seconds, the job's time limit"
    )))
}

/// What the result of the work means, written into `done`.
fn finish_work(
    host: &dyn Host,
    start: &Start<'_>,
    job: &Job,
    now: DateTime<Utc>,
    (params, result): (Resolved, Result<Work, Trouble>),
    state: &mut State,
    done: &mut Record,
) -> (Work, Resolved) {
    let work = match result {
        Ok(work) => {
            done.rows = work.rows;
            done.output.clone_from(&work.output);
            work
        }
        Err(trouble) => {
            let (outcome, detail) = match trouble {
                Trouble::Cancelled => (Outcome::Cancelled, "cancelled".to_string()),
                Trouble::Refused(why) => (Outcome::Refused, why),
                Trouble::Unknown(why) => (Outcome::Unknown, why),
                // Without the data the condition is not false.
                Trouble::Failed(why) if job.condition.is_some() => (Outcome::Unknown, why),
                Trouble::Failed(why) => (Outcome::Failed, why),
            };
            done.outcome = outcome;
            done.detail = Some(params.scrub(&detail));
            if outcome == Outcome::Refused {
                let mut entry = audit_entry(start, job, AuditAction::Refusal);
                entry.reason.clone_from(&done.detail);
                host.audit(entry);
            }
            return (Work::default(), params);
        }
    };
    let Some(condition) = &job.condition else {
        return (work, params);
    };
    let (finding, seen) = match &work.table {
        Some(table) => judge(condition, table, now.naive_utc(), state.seen.as_ref()),
        None => (
            Finding::Unknown("the work gave no rows to judge".into()),
            None,
        ),
    };
    if seen.is_some() {
        state.seen = seen;
    }
    let (outcome, detail) = match finding {
        Finding::True(why) => (Outcome::ConditionTrue, why),
        Finding::False(why) => (Outcome::ConditionFalse, why),
        Finding::Baseline => (
            Outcome::Baseline,
            "first run: the result is remembered for the next one".into(),
        ),
        Finding::Unknown(why) => (Outcome::Unknown, why),
    };
    done.outcome = outcome;
    done.detail = Some(detail);
    (work, params)
}

fn audit_entry(start: &Start<'_>, job: &Job, action: AuditAction) -> AuditEntry {
    AuditEntry {
        at: Utc::now(),
        action,
        actor: actor(),
        connection_id: None,
        connection_name: job.connection.clone(),
        database: job.database.clone(),
        sql_sha256: None,
        sql_redacted: None,
        rows: None,
        subject: Some(format!("job {}", start.name)),
        reason: None,
    }
}

/// The user this process runs as.
pub fn actor() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".into())
}

const CONDITION: &str = "condition";
const TROUBLE: &str = "trouble";
const PAUSED: &str = "paused";

/// What holds after this run.
fn signals(done: &Record, paused: bool) -> Vec<Signal> {
    let detail = done.detail.clone().unwrap_or_default();
    let mut out = Vec::new();
    let mut add = |key: &str, severity, title| {
        out.push(Signal {
            key: key.into(),
            severity,
            title,
        });
    };
    match done.outcome {
        Outcome::ConditionTrue => add(CONDITION, Severity::Warning, detail),
        Outcome::Unknown => add(
            TROUBLE,
            Severity::Critical,
            format!("the result is unknown: {detail}"),
        ),
        Outcome::Failed => add(TROUBLE, Severity::Critical, format!("failed: {detail}")),
        Outcome::Refused => add(TROUBLE, Severity::Critical, format!("refused: {detail}")),
        Outcome::Interrupted => add(TROUBLE, Severity::Critical, detail),
        _ => {}
    }
    let told = matches!(
        done.outcome,
        Outcome::Unknown | Outcome::Failed | Outcome::Refused
    );
    if done.after_interruption && !told {
        add(
            TROUBLE,
            Severity::Critical,
            "the run before this one stopped before it finished; what it did is not known".into(),
        );
    }
    if paused {
        add(
            PAUSED,
            Severity::Critical,
            "paused after repeated failures; run it by hand to resume".into(),
        );
    }
    out
}

fn back_to_normal(key: &str) -> &'static str {
    match key {
        CONDITION => "the condition no longer holds",
        PAUSED => "no longer paused",
        _ => "works again",
    }
}

/// Send what this run has to say to each channel, and remember per channel
/// what arrived there.
async fn tell(
    host: &dyn Host,
    start: &Start<'_>,
    job: &Job,
    work: &Work,
    params: &Resolved,
    state: &mut State,
    done: &mut Record,
) {
    let current = signals(done, state.paused);
    let unjudged = matches!(
        done.outcome,
        Outcome::Unknown | Outcome::Failed | Outcome::Refused | Outcome::Interrupted
    );
    let config = AlertConfig {
        min_severity: Severity::Info,
        ..AlertConfig::default()
    };
    let mut names: Vec<&String> = Vec::new();
    for name in &job.deliver {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let mut snapshot: Option<Snapshot> = None;
    for name in names {
        let Some(channel) = start.file.channels.get(name) else {
            continue;
        };
        let memory = state.channels.entry(name.clone()).or_default();
        let mut before = memory.alerts.clone();
        let mut signals = current.clone();
        if unjudged && let Some(firing) = before.firing.get(CONDITION) {
            // Not known to have ended, so nobody is told that it did.
            signals.push(Signal {
                key: CONDITION.into(),
                severity: firing.severity.unwrap_or(Severity::Warning),
                title: String::new(),
            });
        }
        // Every change is news of its own, and it does not end.
        let each_time = matches!(job.condition, Some(Condition::Changed)) && !unjudged;
        if each_time || (job.repeat && done.outcome == Outcome::ConditionTrue) {
            before.firing.remove(CONDITION);
        }
        // Quiet hours are not offered for jobs, so the time does not matter.
        let (news, after) = decide(&config, &before, &signals, chrono::NaiveTime::MIN);
        let is_report = done.outcome == Outcome::Done;
        let starting = |key: &String| {
            news.iter()
                .any(|n| n.key == *key && n.kind == NotificationKind::Firing)
        };
        let late: Vec<String> = memory
            .unsent
            .iter()
            .filter(|(key, _)| !starting(key))
            .map(|(_, title)| format!("not delivered when it happened: {title}"))
            .collect();
        if news.is_empty() && late.is_empty() && !is_report {
            memory.alerts = after;
            continue;
        }
        let mut lines: Vec<String> = news
            .iter()
            .map(|n| match n.kind {
                NotificationKind::Firing => n.title.clone(),
                NotificationKind::Resolved => back_to_normal(&n.key).to_string(),
            })
            .collect();
        let repeats = !news.is_empty() || !late.is_empty();
        lines.extend(late);
        if is_report {
            lines.insert(0, "finished".into());
        }
        let headline = lines.remove(0);
        if done.missed > 0 {
            lines.push(format!(
                "This run stands in for {} earlier ones that were missed.",
                done.missed
            ));
        }
        if let Some(since) = memory.unsure_since.filter(|_| repeats) {
            lines.push(report::repeat_note(since));
        }
        let with_data = is_report || done.outcome == Outcome::ConditionTrue;
        let message = if with_data {
            let snapshot = snapshot.get_or_insert_with(|| Snapshot::of(start.name, job, work));
            lines.extend(snapshot.notes.iter().cloned());
            report::message(
                start.name,
                job.description.as_deref(),
                &headline,
                &lines,
                snapshot.table.as_ref().map(|table| (table, job.table_rows)),
                snapshot.attachments.clone(),
            )
        } else {
            report::message(
                start.name,
                job.description.as_deref(),
                &headline,
                &lines,
                None,
                Vec::new(),
            )
        };
        let result = host.deliver(channel, &message).await;
        let (word, detail) = match &result {
            Ok(()) => {
                memory.alerts = after;
                memory.unsure_since = None;
                memory.unsent.clear();
                ("sent", None)
            }
            // The old memory stays, so the next run sends it again.
            Err(DeliveryError::Unknown(why)) => {
                memory.unsure_since = Some(Utc::now());
                ("unknown", Some(why.clone()))
            }
            Err(DeliveryError::NotSent(why)) => ("not_sent", Some(why.clone())),
            Err(DeliveryError::Refused(why)) => ("refused", Some(why.clone())),
            Err(error @ DeliveryError::MissingSecret) => ("no_secret", Some(error.to_string())),
        };
        if result.is_err() {
            let firing = news.iter().filter(|n| n.kind == NotificationKind::Firing);
            memory
                .unsent
                .extend(firing.map(|n| (n.key.clone(), n.title.clone())));
        }
        let mut entry = audit_entry(start, job, AuditAction::Delivery);
        entry.subject = Some(format!(
            "job {} to {} channel {name}: {word}",
            start.name,
            channel.kind()
        ));
        entry.rows = with_data.then_some(done.rows).flatten();
        host.audit(entry);
        done.deliveries.push(Sent {
            channel: name.clone(),
            result: word.into(),
            detail: detail.map(|text| params.scrub(&text)),
        });
    }
}

/// The masked rows and files of a message, made once for all channels.
struct Snapshot {
    table: Option<ToolTable>,
    attachments: Vec<Attachment>,
    notes: Vec<String>,
}

impl Snapshot {
    fn of(name: &str, job: &Job, work: &Work) -> Self {
        let mut attachments = Vec::new();
        let mut notes = Vec::new();
        let columns = work.table.as_ref().map_or(0, |table| table.columns.len());
        if columns > 0 && (0..columns).all(|at| work.hidden.get(at) != Some(&false)) {
            notes.push("Hidden because masking is on.".into());
        }
        if let (Some(wanted), Some(table)) = (&job.chart, &work.table) {
            let title = job.description.as_deref().unwrap_or(name);
            match report::chart(wanted, table, &work.hidden, title) {
                Ok(chart) => attachments.push(chart),
                Err(why) => notes.push(format!("There is no chart: {why}.")),
            }
        }
        if let Some(path) = &work.output {
            let file_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            notes.push(format!("Written to {file_name}."));
            if job.attach_output {
                let size = std::fs::metadata(path).map(|m| m.len());
                match size {
                    Ok(size) if size > MAX_ATTACHMENT => {
                        notes.push("The file is too large to attach (over 10 MB).".into());
                    }
                    _ => match std::fs::read(path) {
                        Ok(bytes) => attachments.push(Attachment {
                            media_type: media_type(path).into(),
                            file_name,
                            bytes,
                        }),
                        Err(_) => notes.push("The file could not be attached.".into()),
                    },
                }
            }
        }
        let table = work.table.clone().map(|mut table| {
            report::mask(&mut table, &work.hidden);
            table
        });
        Self {
            table,
            attachments,
            notes,
        }
    }
}

fn media_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("csv") => "text/csv",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
