//! Job queues kept in Redis by BullMQ, Bull, Celery, Sidekiq and RQ: find
//! them, count and list their jobs, look inside one, and change it the way
//! its own library would. Also Redis vector indexes ([`vector`]).
//!
//! Key layouts are the ones in each library's source at a named version (see
//! `plans/killer/streams/queues/inventory.md`). A queue written by a version
//! outside those is listed as unknown and read no further.
//!
//! Every change is one Lua script or one command, so it happens whole or not
//! at all. What a library does in several round trips is refused here.

mod bull;
mod celery;
mod discover;
pub mod json;
pub mod payload;
pub mod port;
mod rq;
mod sidekiq;
pub mod vector;

use chrono::{DateTime, Utc};

pub use discover::{Discovery, discover, find, merge, recount};
pub use payload::Payload;
pub use port::{Cmd, Port, RedisPort, script};

use crate::tool_read::{ReadError, ToolTable};

/// Jobs listed at a time.
pub const PAGE: usize = 50;
/// Active jobs examined when looking for stalled ones.
pub const STALLED_LOOK: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Library {
    BullMq,
    Bull,
    Celery,
    Sidekiq,
    Rq,
}

impl Library {
    /// A product name, never translated.
    pub fn name(self) -> &'static str {
        match self {
            Self::BullMq => "BullMQ",
            Self::Bull => "Bull",
            Self::Celery => "Celery",
            Self::Sidekiq => "Sidekiq",
            Self::Rq => "RQ",
        }
    }

    /// Whether SQLly may change this library's jobs. A line becomes `true`
    /// once the library has passed the checks with real workers in
    /// `plans/killer/streams/queues/review.md`; until then it is view only.
    pub const fn changes_allowed(self) -> bool {
        match self {
            Self::BullMq => false,
            Self::Bull => false,
            Self::Celery => false,
            Self::Sidekiq => false,
            Self::Rq => false,
        }
    }
}

/// How the keys are laid out, which decides what may be read and changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Layout {
    /// BullMQ from before `meta.version`: readable, but which scripts are
    /// right for it cannot be told.
    BullMqOld,
    BullMq5,
    BullMq6,
    Bull,
    Celery,
    Sidekiq,
    Rq,
    /// Not a layout this code knows. Nothing past the name is read.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QueueRef {
    pub library: Library,
    pub layout: Layout,
    /// What comes before the library's own key names: `bull` for BullMQ,
    /// `rq` for RQ, usually nothing for Sidekiq and Celery.
    pub prefix: Vec<u8>,
    /// Empty for the sets a library shares between its queues.
    pub name: Vec<u8>,
}

impl QueueRef {
    pub fn is_shared(&self) -> bool {
        self.name.is_empty()
    }

    pub fn title(&self) -> String {
        String::from_utf8_lossy(&self.name).into_owned()
    }

    /// `prefix` followed by `parts`.
    fn key(&self, parts: &[&[u8]]) -> Vec<u8> {
        let mut key = self.prefix.clone();
        for part in parts {
            key.extend_from_slice(part);
        }
        key
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    Waiting,
    Paused,
    Prioritized,
    Active,
    Stalled,
    Delayed,
    WaitingChildren,
    Retrying,
    Failed,
    Dead,
    Completed,
    Deferred,
    Canceled,
}

/// How fast jobs go through, as far as Redis can say.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Pace {
    /// The library keeps no such figure in Redis.
    #[default]
    NotRecorded,
    /// Counted from the finished jobs still kept. A queue that removes jobs
    /// on completion shows too few.
    Kept {
        done_minute: Option<i64>,
        done_hour: Option<i64>,
        failed_hour: Option<i64>,
    },
    /// The library's own running totals.
    Totals {
        done: Option<i64>,
        failed: Option<i64>,
        done_today: Option<i64>,
        failed_today: Option<i64>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Queue {
    pub at: QueueRef,
    /// The library version found in Redis, as written there.
    pub version: Option<String>,
    pub paused: bool,
    /// In display order. `None`: open the state to find out.
    pub counts: Vec<(State, Option<i64>)>,
    pub pace: Pace,
    /// This queue could not be read; the others were.
    pub error: Option<String>,
}

impl Queue {
    fn new(at: QueueRef, version: Option<String>) -> Self {
        Self {
            at,
            version,
            paused: false,
            counts: Vec::new(),
            pace: Pace::default(),
            error: None,
        }
    }

    pub fn count(&self, state: State) -> Option<i64> {
        self.counts
            .iter()
            .find(|(have, _)| *have == state)
            .and_then(|(_, count)| *count)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Job {
    pub id: Vec<u8>,
    /// The exact member or message Redis holds, which a change names.
    pub entry: Vec<u8>,
    /// The key `entry` sits in, where a state spans several.
    pub key: Vec<u8>,
    pub name: Option<String>,
    pub created: Option<i64>,
    /// When a delayed job becomes due, or a retry runs.
    pub due: Option<i64>,
    pub finished: Option<i64>,
    pub attempts: Option<i64>,
    /// The error's text. May quote job data: mask before showing.
    pub error: Option<String>,
    pub stalled: bool,
    /// Goes back to the front of its queue (BullMQ and Bull `lifo`).
    pub lifo: bool,
}

impl Job {
    /// Whether a change names this job by its whole text, values and all, as
    /// Sidekiq and Celery need, rather than by its id.
    pub fn named_by_its_text(&self) -> bool {
        self.entry != self.id
    }

    pub fn id_text(&self) -> String {
        String::from_utf8_lossy(&self.id).into_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageNote {
    /// Only this many active jobs were examined.
    StalledLookedAt(usize),
    /// Celery results are found by the key scan, so there may be more.
    FromScannedKeys,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub jobs: Vec<Job>,
    /// Where the next page starts, when there may be one.
    pub next: Option<usize>,
    pub note: Option<PageNote>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fact {
    Created,
    Enqueued,
    Started,
    Finished,
    Due,
    Attempts,
    Priority,
    Worker,
    Parent,
    Status,
    Origin,
    Protocol,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    /// Milliseconds since 1970.
    Time(i64),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Detail {
    pub facts: Vec<(Fact, Value)>,
    pub payload: Payload,
    pub result: Payload,
    /// Both may quote job data: [`payload::mask_trace`] before showing.
    pub error: Option<String>,
    pub trace: Option<String>,
}

impl Detail {
    fn fact(&mut self, fact: Fact, value: Option<String>) {
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            self.facts.push((fact, Value::Text(value)));
        }
    }

    fn time(&mut self, fact: Fact, ms: Option<i64>) {
        if let Some(ms) = ms.filter(|ms| *ms > 0) {
            self.facts.push((fact, Value::Time(ms)));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// Run a failed job again.
    Retry,
    /// Run a delayed job now.
    Promote,
    /// Delete the job and what belongs to it.
    Remove,
    /// Delete every job that has not started.
    Drain,
}

/// Why an action is not offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The state has nothing this action applies to.
    NotHere,
    /// See [`Library::changes_allowed`].
    NotTried,
    UnknownVersion,
    /// Bull empties a queue in several steps.
    NotAtomic,
    /// Celery keeps no message to run again.
    NoMessage,
    /// A worker holds the job.
    HeldByWorker,
    /// A uniqueness lock is taken by code inside the application.
    UniqueLock,
    /// The entry is not in a form this code knows.
    Unreadable,
}

/// What one change did, from the script's own answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    Done,
    /// The job moved or ended since the list was read.
    NotFound,
    /// A worker is on it.
    Locked,
    /// It is the next run of a repeating job.
    Scheduled,
    /// The queue is no longer in the layout the script is for.
    LayoutChanged,
    /// Other records depend on it; its library has to do this.
    Linked,
    Unclear,
}

pub async fn jobs(
    port: &dyn Port,
    at: &QueueRef,
    state: State,
    offset: usize,
    scanned_results: &[Vec<u8>],
) -> Result<Page, ReadError> {
    match at.layout {
        Layout::BullMqOld | Layout::BullMq5 | Layout::BullMq6 | Layout::Bull => {
            bull::jobs(port, at, state, offset).await
        }
        Layout::Celery => celery::jobs(port, at, state, offset, scanned_results).await,
        Layout::Sidekiq => sidekiq::jobs(port, at, state, offset).await,
        Layout::Rq => rq::jobs(port, at, state, offset).await,
        Layout::Unknown => Ok(Page::default()),
    }
}

pub async fn detail(port: &dyn Port, at: &QueueRef, job: &Job) -> Result<Detail, ReadError> {
    match at.layout {
        Layout::BullMqOld | Layout::BullMq5 | Layout::BullMq6 | Layout::Bull => {
            bull::detail(port, at, job).await
        }
        Layout::Celery => Ok(celery::detail(job)),
        Layout::Sidekiq => Ok(sidekiq::detail(job)),
        Layout::Rq => rq::detail(port, at, job).await,
        Layout::Unknown => Ok(Detail::default()),
    }
}

/// Why `action` is not possible on jobs in `state`, or `None` when it is.
/// One job can still be refused by [`plan`].
pub fn refusal(at: &QueueRef, state: State, action: Action) -> Option<Refusal> {
    match by_layout(at, state, action) {
        None if !at.library.changes_allowed() => Some(Refusal::NotTried),
        why => why,
    }
}

/// [`refusal`] without the library's own switch.
fn by_layout(at: &QueueRef, state: State, action: Action) -> Option<Refusal> {
    match at.layout {
        Layout::Unknown | Layout::BullMqOld => Some(Refusal::UnknownVersion),
        Layout::BullMq5 | Layout::BullMq6 | Layout::Bull => bull::refusal(at, state, action),
        Layout::Celery => celery::refusal(at, state, action),
        Layout::Sidekiq => sidekiq::refusal(at, state, action),
        Layout::Rq => rq::refusal(at, state, action),
    }
}

/// The commands for `action`: one per job, or one for a drain. `version` is
/// the one the queue was read with; the script checks it is still that.
pub fn plan(
    at: &QueueRef,
    version: Option<&str>,
    state: State,
    action: Action,
    jobs: &[Job],
    now: DateTime<Utc>,
) -> Result<Vec<Cmd>, Refusal> {
    let commands = commands(at, version, state, action, jobs, now)?;
    if at.library.changes_allowed() {
        Ok(commands)
    } else {
        Err(Refusal::NotTried)
    }
}

/// [`plan`] without the library's own switch.
fn commands(
    at: &QueueRef,
    version: Option<&str>,
    state: State,
    action: Action,
    jobs: &[Job],
    now: DateTime<Utc>,
) -> Result<Vec<Cmd>, Refusal> {
    if let Some(why) = by_layout(at, state, action) {
        return Err(why);
    }
    if action != Action::Drain && jobs.is_empty() {
        return Err(Refusal::NotHere);
    }
    let one = |job: Option<&Job>| match at.layout {
        Layout::BullMq5 | Layout::BullMq6 | Layout::Bull => {
            bull::command(at, version, action, job, now)
        }
        Layout::Celery => celery::command(at, action, job),
        Layout::Sidekiq => sidekiq::command(at, state, action, job, now),
        Layout::Rq => rq::command(at, state, action, job, now),
        Layout::Unknown | Layout::BullMqOld => Err(Refusal::UnknownVersion),
    };
    if action == Action::Drain {
        return Ok(vec![one(None)?]);
    }
    jobs.iter().map(|job| one(Some(job))).collect()
}

/// Read the answers of [`plan`]'s commands, in order.
pub fn outcomes(at: &QueueRef, action: Action, replies: &[ToolTable]) -> Vec<Outcome> {
    replies
        .iter()
        .map(|reply| {
            let code = port::scalar(reply).and_then(port::integer);
            match at.layout {
                Layout::BullMq5 | Layout::BullMq6 | Layout::Bull => {
                    bull::outcome(at.layout, action, reply)
                }
                _ => match code {
                    // A drain answers how many jobs went, which may be none.
                    Some(n) if n > 0 || (n == 0 && action == Action::Drain) => Outcome::Done,
                    Some(0) => Outcome::NotFound,
                    Some(-2) => Outcome::Linked,
                    _ => Outcome::Unclear,
                },
            }
        })
        .collect()
}

fn join(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// `EVAL script numkeys keys… args…`.
fn eval(script: &str, keys: &[Vec<u8>], args: &[Vec<u8>]) -> Cmd {
    let mut command: Cmd = vec![
        b"EVAL".to_vec(),
        script.replace("\r\n", "\n").into_bytes(),
        keys.len().to_string().into_bytes(),
    ];
    command.extend(keys.iter().cloned());
    command.extend(args.iter().cloned());
    command
}

/// A Unix time in seconds or milliseconds, as milliseconds. Sidekiq 8 writes
/// milliseconds where 7 wrote seconds, under the same name.
fn unix_ms(value: f64) -> Option<i64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    Some(if value < 1e11 {
        (value * 1000.0) as i64
    } else {
        value as i64
    })
}

fn iso_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.timestamp_millis())
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|at| at.and_utc().timestamp_millis())
        })
}

/// The offset of the page after one that listed `got` of a possible `PAGE`.
fn next_page(offset: usize, got: usize) -> Option<usize> {
    (got >= PAGE).then_some(offset + PAGE)
}

/// `LRANGE` bounds for a page counted from the end of a list, where the next
/// job to run sits.
fn from_tail(offset: usize) -> (Vec<u8>, Vec<u8>) {
    (
        format!("-{}", offset + PAGE).into_bytes(),
        format!("-{}", offset + 1).into_bytes(),
    )
}

fn from_head(offset: usize) -> (Vec<u8>, Vec<u8>) {
    (
        offset.to_string().into_bytes(),
        (offset + PAGE - 1).to_string().into_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read_in_either_unit() {
        assert_eq!(unix_ms(1_700_000_000.5), Some(1_700_000_000_500));
        assert_eq!(unix_ms(1_700_000_000_500.0), Some(1_700_000_000_500));
        assert_eq!(unix_ms(f64::NAN), None);
        assert_eq!(
            iso_ms("2026-01-01T00:00:00.5Z"),
            iso_ms("2026-01-01T00:00:00.500000")
        );
        assert!(iso_ms("soon").is_none());
    }

    /// Such a command must not reach a query tab, which keeps its text.
    #[tokio::test]
    async fn a_change_that_carries_values_is_told_apart() {
        use port::fake::{FakePort, list, s};
        let text = r#"{"class":"Mail","jid":"a","args":["ann"]}"#;
        let port = FakePort::default()
            .on("LRANGE queue:low -50 -1", list(vec![s(text)]))
            .on("LRANGE bull:low:wait -50 -1", list(vec![s("7")]))
            .on("LRANGE rq:queue:low 0 49", list(vec![s("7")]));
        for (library, layout, prefix, carries) in [
            (Library::Sidekiq, Layout::Sidekiq, "", true),
            (Library::BullMq, Layout::BullMq6, "bull", false),
            (Library::Rq, Layout::Rq, "rq", false),
        ] {
            let at = QueueRef {
                library,
                layout,
                prefix: prefix.into(),
                name: b"low".to_vec(),
            };
            let page = jobs(&port, &at, State::Waiting, 0, &[]).await.unwrap();
            assert_eq!(page.jobs.len(), 1, "{library:?}");
            assert_eq!(page.jobs[0].named_by_its_text(), carries);
        }
    }

    /// Turning a library on is a decision: change its line here too, in the
    /// same commit as the notes of its checks with real workers.
    #[test]
    fn a_library_not_tried_with_real_workers_is_view_only() {
        let job = Job {
            id: b"7".to_vec(),
            ..Job::default()
        };
        for (library, layout, allowed) in [
            (Library::BullMq, Layout::BullMq6, false),
            (Library::Bull, Layout::Bull, false),
            (Library::Sidekiq, Layout::Sidekiq, false),
            (Library::Rq, Layout::Rq, false),
            (Library::Celery, Layout::Celery, false),
        ] {
            assert_eq!(library.changes_allowed(), allowed, "{library:?}");
            let at = QueueRef {
                library,
                layout,
                prefix: b"p".to_vec(),
                name: b"q".to_vec(),
            };
            let action = if library == Library::Bull {
                Action::Remove
            } else {
                Action::Drain
            };
            let jobs = std::slice::from_ref(&job);
            let version = Some("bullmq:6.9.3");
            // The script exists; only the switch holds it back.
            assert!(commands(&at, version, State::Waiting, action, jobs, Utc::now()).is_ok());
            assert_eq!(
                plan(&at, version, State::Waiting, action, jobs, Utc::now()).is_ok(),
                allowed,
                "{library:?}"
            );
            assert_eq!(
                refusal(&at, State::Waiting, action),
                (!allowed).then_some(Refusal::NotTried)
            );
        }
    }

    #[test]
    fn an_unknown_layout_offers_nothing() {
        let at = QueueRef {
            library: Library::BullMq,
            layout: Layout::Unknown,
            prefix: b"bull".to_vec(),
            name: b"q".to_vec(),
        };
        for action in [
            Action::Retry,
            Action::Promote,
            Action::Remove,
            Action::Drain,
        ] {
            assert_eq!(
                plan(
                    &at,
                    Some("bullmq:9.0.0"),
                    State::Failed,
                    action,
                    &[Job::default()],
                    Utc::now()
                ),
                Err(Refusal::UnknownVersion)
            );
        }
    }
}
