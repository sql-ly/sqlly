//! BullMQ and Bull. Keys are `<prefix>:<queue>:<type>`, a job is the hash
//! `<prefix>:<queue>:<id>`. Changes run the libraries' own Lua (MIT, in
//! `lua/`), behind a check that the queue still has the layout they are for.

use chrono::{DateTime, Utc};
use sqlly_core::CellValue;

use super::port::{
    Cmd, Port, bytes, cmd, count, integer, items, number, pairs, scalar, server_ms, text,
};
use super::{
    Action, Detail, Fact, Job, Layout, Outcome, Pace, Page, PageNote, Payload, Queue, QueueRef,
    Refusal, STALLED_LOOK, State, eval, from_head, from_tail, json, next_page, payload,
};
use crate::tool_read::{ReadError, ToolTable};

/// Fields a list needs from a job's hash. BullMQ shortened `attemptsMade` to
/// `atm`; both are read.
const LIST_FIELDS: [&[u8]; 9] = [
    b"name",
    b"timestamp",
    b"processedOn",
    b"finishedOn",
    b"failedReason",
    b"atm",
    b"attemptsMade",
    b"opts",
    b"delay",
];

/// Set on the queue's scripts when the layout they need is gone.
const LAYOUT_CHANGED: i64 = -100;

/// The last two arguments are the meta key and the version it must hold.
const SAME_VERSION: &str =
    "if redis.call('HGET', ARGV[#ARGV - 1], 'version') ~= ARGV[#ARGV] then return -100 end\n";
/// The last argument is the BullMQ meta key, which Bull never writes.
const STILL_BULL: &str = "if redis.call('EXISTS', ARGV[#ARGV]) == 1 then return -100 end\n";
/// Bull clears the job's error before it checks that the job is failed.
const STILL_FAILED: &str = "if not redis.call('ZSCORE', KEYS[3], ARGV[1]) then return -2 end\n";

/// Bull makes the next run of a repeating job when this one starts, so without
/// it the job never repeats again. Its own script does not look.
const NOT_NEXT_RUN: &str = "if redis.call('ZSCORE', KEYS[3], ARGV[1]) and string.sub(ARGV[1], 1, 7) == 'repeat:' then return -8 end\n";
/// The same for BullMQ repeatables from before job schedulers: their job id
/// holds a hash where the script expects the scheduler's own key.
const NOT_NEXT_LEGACY_RUN: &str = "if redis.call('HEXISTS', KEYS[1], 'rjk') == 1 then
  local due = redis.call('ZSCORE', KEYS[2], redis.call('HGET', KEYS[1], 'rjk'))
  if due and string.sub(ARGV[1], 1, 7) == 'repeat:' and string.sub(ARGV[1], -#due - 1) == ':' .. due then return -8 end
end\n";

fn is_mq(layout: Layout) -> bool {
    layout != Layout::Bull
}

/// `<prefix>:<queue>:<part>`.
fn key(at: &QueueRef, part: &[u8]) -> Vec<u8> {
    at.key(&[b":", &at.name, b":", part])
}

pub fn states(layout: Layout) -> &'static [(State, &'static [u8], bool)] {
    // State, key, and whether it is a sorted set.
    const MQ: &[(State, &[u8], bool)] = &[
        (State::Waiting, b"wait", false),
        (State::Paused, b"paused", false),
        (State::Prioritized, b"prioritized", true),
        (State::Active, b"active", false),
        (State::Delayed, b"delayed", true),
        (State::WaitingChildren, b"waiting-children", true),
        (State::Failed, b"failed", true),
        (State::Completed, b"completed", true),
    ];
    const BULL: &[(State, &[u8], bool)] = &[
        (State::Waiting, b"wait", false),
        (State::Paused, b"paused", false),
        (State::Active, b"active", false),
        (State::Delayed, b"delayed", true),
        (State::Failed, b"failed", true),
        (State::Completed, b"completed", true),
    ];
    if is_mq(layout) { MQ } else { BULL }
}

/// Fill in the counts of a queue whose layout is known.
pub async fn overview(port: &dyn Port, queue: &mut Queue) -> Result<(), ReadError> {
    let at = queue.at.clone();
    let now = server_ms(port.read(&[cmd([b"TIME"])]).await?.first());
    let mut commands: Vec<Cmd> = states(at.layout)
        .iter()
        .map(|(_, part, sorted)| {
            let command: &[u8] = if *sorted { b"ZCARD" } else { b"LLEN" };
            cmd([command, &key(&at, part)])
        })
        .collect();
    let counted = commands.len();
    // Before 5.0 the last element of `wait` could be a marker, not a job.
    commands.push(cmd([b"LINDEX", &key(&at, b"wait"), b"-1"]));
    commands.push(if is_mq(at.layout) {
        cmd([b"HGET", &key(&at, b"meta"), b"paused"])
    } else {
        cmd([b"GET", &key(&at, b"meta-paused")])
    });
    if let Some(now) = now {
        for (part, back) in [
            (&b"completed"[..], 60_000),
            (&b"completed"[..], 3_600_000),
            (&b"failed"[..], 3_600_000),
        ] {
            let from = (now - back).to_string();
            commands.push(cmd([b"ZCOUNT", &key(&at, part), from.as_bytes(), b"+inf"]));
        }
    }
    let replies = port.read(&commands).await?;
    let marker = replies
        .get(counted)
        .and_then(scalar)
        .and_then(bytes)
        .is_some_and(|last| is_marker(&last));
    queue.counts = Vec::new();
    for (i, (state, ..)) in states(at.layout).iter().enumerate() {
        let mut n = count(replies.get(i));
        if *state == State::Waiting && marker {
            n = n.map(|n| n - 1);
        }
        queue.counts.push((*state, n));
        if *state == State::Active {
            queue.counts.push((State::Stalled, None));
        }
    }
    queue.paused = replies
        .get(counted + 1)
        .and_then(scalar)
        .is_some_and(|cell| *cell != CellValue::Null);
    queue.pace = if now.is_some() {
        Pace::Kept {
            done_minute: count(replies.get(counted + 2)),
            done_hour: count(replies.get(counted + 3)),
            failed_hour: count(replies.get(counted + 4)),
        }
    } else {
        Pace::NotRecorded
    };
    Ok(())
}

/// BullMQ before 5 kept `0:<delay>` in the wait list to wake its workers.
fn is_marker(id: &[u8]) -> bool {
    id.starts_with(b"0:")
}

pub async fn jobs(
    port: &dyn Port,
    at: &QueueRef,
    state: State,
    offset: usize,
) -> Result<Page, ReadError> {
    let stalled_only = state == State::Stalled;
    let listed = if stalled_only { State::Active } else { state };
    let Some((_, part, sorted)) = states(at.layout).iter().find(|(s, ..)| *s == listed) else {
        return Ok(Page::default());
    };
    let list = key(at, part);
    // Finished jobs newest first, the others in the order they will run.
    let newest_first = matches!(state, State::Failed | State::Completed);
    let command = if *sorted {
        let (from, to) = from_head(offset);
        let command: &[u8] = if newest_first {
            b"ZREVRANGE"
        } else {
            b"ZRANGE"
        };
        cmd([command, &list, &from, &to, b"WITHSCORES"])
    } else if stalled_only {
        let to = (STALLED_LOOK - 1).to_string();
        cmd([b"LRANGE", &list, b"0", to.as_bytes()])
    } else {
        let (from, to) = from_tail(offset);
        cmd([b"LRANGE", &list, &from, &to])
    };
    let replies = port.read(&[command]).await?;
    let Some(reply) = replies.first() else {
        return Ok(Page::default());
    };
    let mut ids: Vec<(Vec<u8>, Option<f64>)> = if *sorted {
        pairs(reply)
            .into_iter()
            .map(|(id, score)| (id, number(&score)))
            .collect()
    } else {
        let mut ids: Vec<_> = items(reply)
            .iter()
            .filter_map(bytes)
            .map(|id| (id, None))
            .collect();
        if !stalled_only {
            ids.reverse();
        }
        ids
    };
    let got = ids.len();
    ids.retain(|(id, _)| !is_marker(id));

    let held = listed == State::Active;
    let mut commands = Vec::new();
    for (id, _) in &ids {
        let mut fields = cmd([b"HMGET", &key(at, id)]);
        fields.extend(LIST_FIELDS.iter().map(|f| f.to_vec()));
        commands.push(fields);
        if held {
            let mut lock = key(at, id);
            lock.extend_from_slice(b":lock");
            commands.push(cmd([b"EXISTS", &lock]));
        }
    }
    let replies = port.read(&commands).await?;
    let mut rows = Vec::with_capacity(ids.len());
    let mut replies = replies.iter();
    for (id, score) in ids {
        let fields = replies.next().map(items).unwrap_or_default();
        // Read after the list: a job that just finished has no lock either,
        // so only one still marked as started and unfinished counts.
        let locked = held && count(replies.next()) == Some(1);
        let mut job = job_from(&fields, id);
        job.stalled = held && !locked && job.finished.is_none();
        if state == State::Delayed {
            // The low 12 bits order jobs due in the same millisecond.
            job.due = score.map(|score| (score / 4096.0) as i64);
        }
        rows.push(job);
    }
    if stalled_only {
        rows.retain(|job| job.stalled);
        return Ok(Page {
            jobs: rows,
            next: None,
            note: (got >= STALLED_LOOK).then_some(PageNote::StalledLookedAt(STALLED_LOOK)),
        });
    }
    Ok(Page {
        jobs: rows,
        next: next_page(offset, got),
        note: None,
    })
}

fn job_from(fields: &[CellValue], id: Vec<u8>) -> Job {
    let field = |at: usize| fields.get(at).unwrap_or(&CellValue::Null);
    let options = text(field(7)).unwrap_or_default();
    Job {
        entry: id.clone(),
        id,
        name: text(field(0)),
        created: integer(field(1)),
        finished: integer(field(3)),
        error: text(field(4)).filter(|e| !e.is_empty()),
        attempts: integer(field(5)).or_else(|| integer(field(6))),
        lifo: json::members(&options)
            .is_some_and(|options| json::member(&options, "lifo") == Some("true")),
        ..Job::default()
    }
}

pub async fn detail(port: &dyn Port, at: &QueueRef, job: &Job) -> Result<Detail, ReadError> {
    let hash = key(at, &job.id);
    const LARGE: [&[u8]; 3] = [b"data", b"returnvalue", b"stacktrace"];
    let sizes = port
        .read(&LARGE.map(|field| cmd([b"HSTRLEN", &hash, field])))
        .await?;
    let sizes: Vec<usize> = (0..LARGE.len())
        .map(|i| count(sizes.get(i)).unwrap_or(0).max(0) as usize)
        .collect();
    let mut wanted: Vec<&[u8]> = vec![
        &b"timestamp"[..],
        b"processedOn",
        b"finishedOn",
        b"atm",
        b"attemptsMade",
        b"priority",
        b"pb",
        b"parentKey",
        b"failedReason",
    ];
    let small = wanted.len();
    let loaded: Vec<bool> = sizes.iter().map(|n| *n <= payload::MAX_BYTES).collect();
    for (field, load) in LARGE.iter().zip(&loaded) {
        if *load {
            wanted.push(field);
        }
    }
    let mut command = cmd([b"HMGET", &hash]);
    command.extend(wanted.iter().map(|f| f.to_vec()));
    let replies = port.read(&[command]).await?;
    let fields = replies.first().map(items).unwrap_or_default();
    let field = |at: usize| fields.get(at).unwrap_or(&CellValue::Null);
    let mut rest = small;
    let mut large = |i: usize| {
        if loaded[i] {
            rest += 1;
            Payload::from_bytes(bytes(field(rest - 1)).unwrap_or_default())
        } else {
            Payload::TooLarge(sizes[i])
        }
    };
    let (data, result, trace) = (large(0), large(1), large(2));
    let mut detail = Detail {
        payload: data,
        result,
        error: text(field(8)).filter(|e| !e.is_empty()),
        ..Detail::default()
    };
    // The stack traces are a JSON array, one per attempt; the last is ours.
    if let Payload::Json(text) = trace {
        detail.trace = serde_json::from_str::<Vec<String>>(&text)
            .ok()
            .and_then(|mut traces| traces.pop());
    }
    detail.time(Fact::Created, integer(field(0)));
    detail.time(Fact::Due, job.due);
    detail.time(Fact::Started, integer(field(1)));
    detail.time(Fact::Finished, integer(field(2)));
    detail.fact(Fact::Attempts, text(field(3)).or_else(|| text(field(4))));
    detail.fact(Fact::Priority, text(field(5)).filter(|p| p != "0"));
    detail.fact(Fact::Worker, text(field(6)));
    detail.fact(Fact::Parent, text(field(7)));
    Ok(detail)
}

pub fn refusal(at: &QueueRef, state: State, action: Action) -> Option<Refusal> {
    let fits = match action {
        Action::Retry => state == State::Failed,
        Action::Promote => state == State::Delayed,
        Action::Remove => {
            if matches!(state, State::Active | State::Stalled) {
                return Some(Refusal::HeldByWorker);
            }
            true
        }
        Action::Drain => {
            if !is_mq(at.layout) {
                return Some(Refusal::NotAtomic);
            }
            true
        }
    };
    (!fits).then_some(Refusal::NotHere)
}

pub fn command(
    at: &QueueRef,
    version: Option<&str>,
    action: Action,
    job: Option<&Job>,
    now: DateTime<Utc>,
) -> Result<Cmd, Refusal> {
    let k = |part: &[u8]| key(at, part);
    let base = k(b"");
    let empty = Job::default();
    let job = job.unwrap_or(&empty);
    let id = job.id.clone();
    let push = if job.lifo { b"RPUSH" } else { b"LPUSH" }.to_vec();
    if at.layout == Layout::Bull {
        // Bull announces the job on `waiting@<its own id>`; any id will do.
        let token = uuid::Uuid::new_v4().to_string().into_bytes();
        let mut lock = k(&id);
        lock.extend_from_slice(b":lock");
        let mut logs = k(&id);
        logs.extend_from_slice(b":logs");
        let (script, keys, mut args) = match action {
            Action::Retry => (
                format!(
                    "{STILL_BULL}{STILL_FAILED}{}",
                    include_str!("lua/bull-4.16.5/reprocessJob-6.lua")
                ),
                vec![
                    k(&id),
                    lock,
                    k(b"failed"),
                    k(b"wait"),
                    k(b"meta-paused"),
                    k(b"paused"),
                ],
                vec![
                    id,
                    push,
                    token,
                    now.timestamp_millis().to_string().into_bytes(),
                ],
            ),
            Action::Promote => (
                format!(
                    "{STILL_BULL}{}",
                    include_str!("lua/bull-4.16.5/promote-5.lua")
                ),
                vec![
                    k(b"delayed"),
                    k(b"wait"),
                    k(b"paused"),
                    k(b"meta-paused"),
                    k(b"priority"),
                ],
                vec![base, id, token],
            ),
            Action::Remove => (
                format!(
                    "{STILL_BULL}{NOT_NEXT_RUN}{}",
                    include_str!("lua/bull-4.16.5/removeJob-11.lua")
                ),
                vec![
                    k(b"active"),
                    k(b"wait"),
                    k(b"delayed"),
                    k(b"paused"),
                    k(b"completed"),
                    k(b"failed"),
                    k(b"priority"),
                    k(&id),
                    logs,
                    k(b"limiter"),
                    base,
                ],
                vec![id, token],
            ),
            Action::Drain => return Err(Refusal::NotAtomic),
        };
        args.push(k(b"meta"));
        return Ok(eval(&script, &keys, &args));
    }

    let version = version.ok_or(Refusal::UnknownVersion)?;
    let six = at.layout == Layout::BullMq6;
    let (script, keys, mut args) = match action {
        Action::Retry => {
            let mut keys = vec![k(&id), k(b"events"), k(b"failed"), k(b"wait"), k(b"meta")];
            let script = if six {
                keys.extend([k(b"active"), k(b"marker"), k(b"prioritized"), k(b"pc")]);
                include_str!("lua/bullmq-6.9.3/reprocessJob-9.lua")
            } else {
                keys.extend([k(b"paused"), k(b"active"), k(b"marker")]);
                include_str!("lua/bullmq-5.81.6/reprocessJob-8.lua")
            };
            let args = vec![
                id,
                push,
                b"failedReason".to_vec(),
                b"failed".to_vec(),
                b"0".to_vec(),
                b"0".to_vec(),
            ];
            (script, keys, args)
        }
        Action::Promote => (
            if six {
                include_str!("lua/bullmq-6.9.3/promote-9.lua")
            } else {
                include_str!("lua/bullmq-5.81.6/promote-9.lua")
            },
            vec![
                k(b"delayed"),
                k(b"wait"),
                k(b"paused"),
                k(b"meta"),
                k(b"prioritized"),
                k(b"active"),
                k(b"pc"),
                k(b"events"),
                k(b"marker"),
            ],
            vec![base, id],
        ),
        Action::Remove => (
            if six {
                include_str!("lua/bullmq-6.9.3/removeJob-2.lua")
            } else {
                include_str!("lua/bullmq-5.81.6/removeJob-2.lua")
            },
            vec![k(&id), k(b"repeat")],
            // With its child jobs, as `job.remove()` does.
            vec![id, b"1".to_vec(), base],
        ),
        Action::Drain => (
            if six {
                include_str!("lua/bullmq-6.9.3/drain-5.lua")
            } else {
                include_str!("lua/bullmq-5.81.6/drain-5.lua")
            },
            vec![
                k(b"wait"),
                k(b"paused"),
                k(b"delayed"),
                k(b"prioritized"),
                k(b"repeat"),
            ],
            // Delayed jobs stay, as `queue.drain()` leaves them.
            vec![base, b"0".to_vec()],
        ),
    };
    args.push(k(b"meta"));
    args.push(version.as_bytes().to_vec());
    let guard = if action == Action::Remove {
        NOT_NEXT_LEGACY_RUN
    } else {
        ""
    };
    Ok(eval(
        &format!("{SAME_VERSION}{guard}{script}"),
        &keys,
        &args,
    ))
}

pub fn outcome(layout: Layout, action: Action, reply: &ToolTable) -> Outcome {
    let code = scalar(reply).and_then(integer);
    if code == Some(LAYOUT_CHANGED) {
        return Outcome::LayoutChanged;
    }
    if is_mq(layout) {
        match (action, code) {
            // `drain` ends without an answer.
            (Action::Drain, _) => Outcome::Done,
            (Action::Retry, Some(1)) | (Action::Promote, Some(0)) | (Action::Remove, Some(1)) => {
                Outcome::Done
            }
            (Action::Retry, Some(-1 | -3)) | (Action::Promote, Some(-3)) => Outcome::NotFound,
            (Action::Remove, Some(0)) => Outcome::Locked,
            (Action::Remove, Some(-8)) => Outcome::Scheduled,
            _ => Outcome::Unclear,
        }
    } else {
        match (action, code) {
            (Action::Retry, Some(1)) | (Action::Promote, Some(0)) | (Action::Remove, Some(1)) => {
                Outcome::Done
            }
            (Action::Retry, Some(0 | -2)) | (Action::Promote, Some(-1)) => Outcome::NotFound,
            (Action::Retry, Some(-1)) | (Action::Remove, Some(0)) => Outcome::Locked,
            (Action::Remove, Some(-8)) => Outcome::Scheduled,
            _ => Outcome::Unclear,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::port::fake::{FakePort, list, one, s, two};
    use super::super::{Library, commands};
    use super::*;

    fn at(layout: Layout) -> QueueRef {
        QueueRef {
            library: if layout == Layout::Bull {
                Library::Bull
            } else {
                Library::BullMq
            },
            layout,
            prefix: b"bull".to_vec(),
            name: b"mail".to_vec(),
        }
    }

    fn one_job() -> Job {
        Job {
            id: b"7".to_vec(),
            ..Job::default()
        }
    }

    #[test]
    fn every_script_gets_as_many_keys_as_it_reads() {
        for layout in [Layout::Bull, Layout::BullMq5, Layout::BullMq6] {
            for (state, action) in [
                (State::Failed, Action::Retry),
                (State::Delayed, Action::Promote),
                (State::Waiting, Action::Remove),
                (State::Waiting, Action::Drain),
            ] {
                let plan = commands(
                    &at(layout),
                    Some("bullmq:5.1.0"),
                    state,
                    action,
                    &[one_job()],
                    Utc::now(),
                );
                if layout == Layout::Bull && action == Action::Drain {
                    assert_eq!(plan, Err(Refusal::NotAtomic));
                    continue;
                }
                let command = plan.unwrap().remove(0);
                let script = String::from_utf8(command[1].clone()).unwrap();
                let keys: usize = String::from_utf8(command[2].clone())
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(
                    script.contains(&format!("KEYS[{keys}]")),
                    "{layout:?} {action:?}"
                );
                assert!(!script.contains(&format!("KEYS[{}]", keys + 1)));
                let args = command.len() - 3 - keys;
                let guards = if layout == Layout::Bull { 1 } else { 2 };
                assert!(!script.contains(&format!("ARGV[{}]", args - guards + 1)));
                assert!(
                    script.starts_with("if redis.call("),
                    "the guard comes first"
                );
                // Every key of a hash-tagged queue is in one slot.
                assert!(
                    command[3..3 + keys]
                        .iter()
                        .all(|k| k.starts_with(b"bull:mail:"))
                );
            }
        }
    }

    #[test]
    fn the_next_run_of_a_repeating_job_is_not_removed() {
        for layout in [Layout::Bull, Layout::BullMq5, Layout::BullMq6] {
            let c = command(
                &at(layout),
                Some("v"),
                Action::Remove,
                Some(&one_job()),
                Utc::now(),
            )
            .unwrap();
            let script = String::from_utf8(c[1].clone()).unwrap();
            // Before the library's script changes anything.
            let guard = script.find("== 'repeat:'").unwrap();
            assert!(guard < script.find("local rcall").unwrap(), "{layout:?}");
            // The key the guard reads: `delayed` in Bull, `repeat` in BullMQ.
            let (at_key, want) = if layout == Layout::Bull {
                (5, b"bull:mail:delayed".to_vec())
            } else {
                (4, b"bull:mail:repeat".to_vec())
            };
            assert_eq!(c[at_key], want);
            assert_eq!(
                outcome(layout, Action::Remove, &one(CellValue::I64(-8))),
                Outcome::Scheduled
            );
        }
    }

    #[test]
    fn five_and_six_differ_in_the_keys_of_a_retry() {
        let keys = |layout| {
            let c = commands(
                &at(layout),
                Some("v"),
                State::Failed,
                Action::Retry,
                &[one_job()],
                Utc::now(),
            )
            .unwrap()
            .remove(0);
            c[3..].to_vec()
        };
        assert_eq!(keys(Layout::BullMq5)[5], b"bull:mail:paused".to_vec());
        assert_eq!(keys(Layout::BullMq6)[5], b"bull:mail:active".to_vec());
        assert_eq!(keys(Layout::BullMq6)[8], b"bull:mail:pc".to_vec());
    }

    #[test]
    fn answers_mean_different_things_per_library() {
        let reply = |n| one(CellValue::I64(n));
        assert_eq!(
            outcome(Layout::BullMq6, Action::Promote, &reply(0)),
            Outcome::Done
        );
        assert_eq!(
            outcome(Layout::BullMq5, Action::Remove, &reply(0)),
            Outcome::Locked
        );
        assert_eq!(
            outcome(Layout::Bull, Action::Retry, &reply(0)),
            Outcome::NotFound
        );
        assert_eq!(
            outcome(Layout::Bull, Action::Retry, &reply(-100)),
            Outcome::LayoutChanged
        );
        assert_eq!(
            outcome(Layout::BullMq6, Action::Drain, &one(CellValue::Null)),
            Outcome::Done
        );
        assert_eq!(
            outcome(Layout::BullMq6, Action::Retry, &one(CellValue::Null)),
            Outcome::Unclear
        );
    }

    #[tokio::test]
    async fn an_active_job_without_a_lock_is_stalled() {
        let fields =
            "name timestamp processedOn finishedOn failedReason atm attemptsMade opts delay";
        let row = || list(vec![s("send"), s("1"), s("2")]);
        let port = FakePort::default()
            .on("LRANGE bull:mail:active 0 199", list(vec![s("1"), s("2")]))
            .on(&format!("HMGET bull:mail:1 {fields}"), row())
            .on(&format!("HMGET bull:mail:2 {fields}"), row())
            .on("EXISTS bull:mail:1:lock", one(CellValue::I64(1)));
        let page = jobs(&port, &at(Layout::BullMq6), State::Stalled, 0)
            .await
            .unwrap();
        assert_eq!(page.jobs.len(), 1);
        assert_eq!(page.jobs[0].id, b"2".to_vec());
        assert_eq!(page.note, None);
    }

    #[tokio::test]
    async fn a_delayed_score_becomes_its_due_time() {
        let due = 1_700_000_000_000i64;
        let port = FakePort::default().on(
            "ZRANGE bull:mail:delayed 0 49 WITHSCORES",
            two(
                ["member", "score"],
                vec![(s("9"), s(&(due * 4096 + 5).to_string()))],
            ),
        );
        let page = jobs(&port, &at(Layout::BullMq5), State::Delayed, 0)
            .await
            .unwrap();
        assert_eq!(page.jobs[0].due, Some(due));
    }

    #[tokio::test]
    async fn a_marker_is_not_counted_as_a_job() {
        let port = FakePort::default()
            .on("LLEN bull:mail:wait", one(CellValue::I64(3)))
            .on("LINDEX bull:mail:wait -1", one(s("0:0")));
        let mut queue = Queue::new(at(Layout::BullMqOld), None);
        overview(&port, &mut queue).await.unwrap();
        assert_eq!(queue.count(State::Waiting), Some(2));
    }

    #[tokio::test]
    async fn a_huge_payload_is_not_loaded() {
        let port = FakePort::default()
            .on("HSTRLEN bull:mail:7 data", one(CellValue::I64(50_000_000)))
            .on(
                "HMGET bull:mail:7 timestamp processedOn finishedOn atm attemptsMade priority pb parentKey failedReason returnvalue stacktrace",
                list(vec![
                    s("5"),
                    CellValue::Null,
                    CellValue::Null,
                    s("2"),
                    CellValue::Null,
                    s("0"),
                    CellValue::Null,
                    CellValue::Null,
                    s("boom"),
                    s("{\"ok\":1}"),
                    s("[\"first\",\"Error: x\\n    at f (a.js:1:2)\"]"),
                ]),
            );
        let detail = detail(&port, &at(Layout::BullMq6), &one_job())
            .await
            .unwrap();
        assert_eq!(detail.payload, Payload::TooLarge(50_000_000));
        assert_eq!(detail.result, Payload::Json("{\"ok\":1}".into()));
        assert!(detail.trace.unwrap().contains("a.js:1:2"));
    }
}
