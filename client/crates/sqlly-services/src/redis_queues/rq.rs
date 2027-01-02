//! RQ 1 to 3. `<prefix>:queues` names the lists `<prefix>:queue:<name>`, a
//! job is the hash `<prefix>:job:<id>`, and one sorted set per state and
//! queue holds job ids. A job's data is a pickle unless the application
//! chose the JSON serializer.

use chrono::{DateTime, Utc};
use sqlly_core::CellValue;

use super::port::{
    Cmd, Port, bytes, cmd, count, integer, items, number, pairs, scalar, server_ms, text,
};
use super::{
    Action, Detail, Fact, Job, Layout, Library, Pace, Page, Payload, Queue, QueueRef, Refusal,
    State, eval, from_head, iso_ms, json, next_page, payload,
};
use crate::tool_read::ReadError;

const NEWEST: u32 = 3;

const REGISTRIES: [(State, &[u8]); 6] = [
    (State::Active, b"wip"),
    (State::Delayed, b"scheduled"),
    (State::Deferred, b"deferred"),
    (State::Failed, b"failed"),
    (State::Completed, b"finished"),
    (State::Canceled, b"canceled"),
];

/// `Registry.requeue` and the scheduler's step for a due job, in one go.
/// ARGV: job id, time, queue key, queue name, "1" to clear the last run.
const ENQUEUE: &str = "local job = redis.call('HMGET', KEYS[1], 'data', 'timeout', 'rate_limit_key', 'origin', 'ttl', 'enqueue_at_front', 'enqueue_at_front_on_retry', 'ended_at')
if not job[1] then return 0 end
if (job[3] and job[3] ~= '') or not job[2] or job[4] ~= ARGV[4] then return -2 end
if redis.call('ZREM', KEYS[2], ARGV[1]) == 0 then return 0 end
redis.call('HSET', KEYS[1], 'status', 'queued', 'enqueued_at', ARGV[2])
local front = job[6] == '1'
if ARGV[5] == '1' then
  redis.call('HSET', KEYS[1], 'started_at', '', 'ended_at', '')
  redis.call('HDEL', KEYS[1], 'exc_info')
  front = false
elseif job[7] == '1' and job[8] and job[8] ~= '' then
  front = true
end
local ttl = tonumber(job[5] or '')
if ttl and ttl > 0 then
  redis.call('EXPIRE', KEYS[1], ttl)
  redis.call('EXPIRE', KEYS[5], ttl)
  redis.call('EXPIRE', KEYS[6], ttl)
end
redis.call('SADD', KEYS[3], ARGV[3])
if front then redis.call('LPUSH', KEYS[4], ARGV[1]) else redis.call('RPUSH', KEYS[4], ARGV[1]) end
return 1";

/// `Job.delete` for a job nothing else refers to. RQ also deletes each
/// execution and its place in the worker's index, so a job with one is left.
/// KEYS: job, queue, dependents, dependencies, results, executions, then the
/// registries. ARGV: job id, queue name.
const DELETE: &str = "local job = redis.call('HMGET', KEYS[1], 'data', 'status', 'group_id', 'rate_limit_key', 'origin')
if not job[1] then return 0 end
if job[2] == 'started' or (job[3] and job[3] ~= '') or (job[4] and job[4] ~= '') or job[5] ~= ARGV[2] then return -2 end
if redis.call('EXISTS', KEYS[3], KEYS[6]) > 0 then return -2 end
redis.call('LREM', KEYS[2], 1, ARGV[1])
for i = 7, #KEYS do redis.call('ZREM', KEYS[i], ARGV[1]) end
redis.call('DEL', KEYS[1], KEYS[3], KEYS[4], KEYS[5], KEYS[6])
return 1";

/// `Queue.empty`, RQ's own script. ARGV: job and result key prefixes.
const EMPTY: &str = "local count = 0
while true do
  local id = redis.call('LPOP', KEYS[1])
  if id == false then break end
  redis.call('DEL', ARGV[1] .. id, ARGV[2] .. id)
  redis.call('DEL', ARGV[1] .. id .. ':dependents')
  count = count + 1
end
return count";

fn registry(at: &QueueRef, part: &[u8]) -> Vec<u8> {
    at.key(&[b":", part, b":", &at.name])
}

fn queue_key(at: &QueueRef) -> Vec<u8> {
    at.key(&[b":queue:", &at.name])
}

fn job_key(at: &QueueRef, id: &[u8]) -> Vec<u8> {
    at.key(&[b":job:", id])
}

pub async fn overview(
    port: &dyn Port,
    prefix: &[u8],
    names: Vec<Vec<u8>>,
) -> Result<Vec<Queue>, ReadError> {
    let at = |name: &[u8], layout| QueueRef {
        library: Library::Rq,
        layout,
        prefix: prefix.to_vec(),
        name: name.to_vec(),
    };
    let any = at(b"", Layout::Rq);
    let head = port
        .read(&[cmd([b"SMEMBERS", &any.key(&[b":workers"])]), cmd([b"TIME"])])
        .await?;
    let workers: Vec<Cmd> = head
        .first()
        .map(items)
        .unwrap_or_default()
        .iter()
        .filter_map(bytes)
        .map(|worker| {
            cmd([
                b"HMGET",
                &worker,
                b"version",
                b"successful_job_count",
                b"failed_job_count",
                b"queues",
            ])
        })
        .collect();
    let now = server_ms(head.get(1)).map(|ms| ms / 1000);
    let major = |v: &str| v.split('.').next().and_then(|m| m.parse::<u32>().ok());
    let mut version: Option<String> = None;
    // Only a worker of this one queue tells how fast the queue is.
    let mut worked: Vec<(String, i64, i64)> = Vec::new();
    for reply in port.read(&workers).await? {
        let fields = items(&reply);
        let field = |i: usize| fields.get(i).unwrap_or(&CellValue::Null);
        let found = text(field(0));
        if found.as_deref().and_then(major) > version.as_deref().and_then(major) {
            version = found;
        }
        worked.push((
            text(field(3)).unwrap_or_default(),
            integer(field(1)).unwrap_or(0),
            integer(field(2)).unwrap_or(0),
        ));
    }
    let known = version
        .as_deref()
        .and_then(major)
        .is_none_or(|m| m <= NEWEST);
    let layout = if known { Layout::Rq } else { Layout::Unknown };
    let mut queues: Vec<Queue> = names
        .iter()
        .map(|name| Queue::new(at(name, layout), version.clone()))
        .collect();
    if !known {
        return Ok(queues);
    }
    for queue in &mut queues {
        let at = queue.at.clone();
        let mut reads = vec![cmd([b"LLEN", &queue_key(&at)])];
        reads.extend(
            REGISTRIES
                .iter()
                .map(|(_, part)| cmd([b"ZCARD", &registry(&at, part)])),
        );
        if let Some(now) = now {
            // A score is when the worker must have reported again.
            let before = format!("({now}");
            reads.push(cmd([
                b"ZCOUNT",
                &registry(&at, b"wip"),
                b"-inf",
                before.as_bytes(),
            ]));
        }
        let replies = port.read(&reads).await?;
        queue.counts.push((State::Waiting, count(replies.first())));
        for (i, (state, _)) in REGISTRIES.iter().enumerate() {
            queue.counts.push((*state, count(replies.get(i + 1))));
            if *state == State::Active {
                let late = count(replies.get(REGISTRIES.len() + 1));
                queue.counts.push((State::Stalled, late));
            }
        }
        let name = at.title();
        let mine: Vec<_> = worked.iter().filter(|(on, ..)| *on == name).collect();
        if !mine.is_empty() {
            queue.pace = Pace::Totals {
                done: Some(mine.iter().map(|(_, done, _)| done).sum()),
                failed: Some(mine.iter().map(|(.., failed)| failed).sum()),
                done_today: None,
                failed_today: None,
            };
        }
    }
    Ok(queues)
}

pub async fn jobs(
    port: &dyn Port,
    at: &QueueRef,
    state: State,
    offset: usize,
) -> Result<Page, ReadError> {
    let (from, to) = from_head(offset);
    let listed = if state == State::Stalled {
        State::Active
    } else {
        state
    };
    let part = REGISTRIES
        .iter()
        .find(|(s, _)| *s == listed)
        .map(|(_, p)| *p);
    let mut commands = vec![cmd([b"TIME"])];
    commands.push(match part {
        None if state == State::Waiting => cmd([b"LRANGE", &queue_key(at), &from, &to]),
        None => return Ok(Page::default()),
        // The scores of finished and failed jobs are when they expire, so
        // the highest is the newest only while one lifetime is in use.
        Some(p) if matches!(state, State::Failed | State::Completed) => {
            cmd([b"ZREVRANGE", &registry(at, p), &from, &to, b"WITHSCORES"])
        }
        Some(p) => cmd([b"ZRANGE", &registry(at, p), &from, &to, b"WITHSCORES"]),
    });
    let replies = port.read(&commands).await?;
    let now = server_ms(replies.first()).map(|ms| ms / 1000);
    let entries: Vec<(Vec<u8>, Option<f64>)> = match (replies.get(1), part) {
        (Some(reply), Some(_)) => pairs(reply)
            .into_iter()
            .map(|(id, score)| (id, number(&score)))
            .collect(),
        (Some(reply), None) => items(reply)
            .iter()
            .filter_map(bytes)
            .map(|id| (id, None))
            .collect(),
        (None, _) => Vec::new(),
    };
    let got = entries.len();
    let late = |score: Option<f64>| {
        listed == State::Active
            && matches!((score, now), (Some(score), Some(now)) if score < now as f64)
    };
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|(_, score)| state != State::Stalled || late(*score))
        .collect();
    let reads: Vec<Cmd> = entries
        .iter()
        .map(|(entry, _)| {
            cmd([
                b"HMGET",
                &job_key(at, job_id(entry, listed == State::Active)),
                b"description",
                b"created_at",
                b"ended_at",
            ])
        })
        .collect();
    let replies = port.read(&reads).await?;
    let jobs = entries
        .into_iter()
        .enumerate()
        .map(|(i, (entry, score))| {
            let fields = replies.get(i).map(items).unwrap_or_default();
            let field = |i: usize| fields.get(i).and_then(text);
            Job {
                id: job_id(&entry, listed == State::Active).to_vec(),
                // `module.function(arguments)`: the arguments are job data.
                name: field(0).map(|d| function_of(&d)),
                created: field(1).and_then(|t| iso_ms(&t)),
                finished: field(2).and_then(|t| iso_ms(&t)),
                due: score
                    .filter(|_| state == State::Delayed)
                    .map(|s| (s * 1000.0) as i64),
                stalled: late(score),
                entry,
                ..Job::default()
            }
        })
        .collect();
    Ok(Page {
        jobs,
        next: next_page(offset, got),
        note: None,
    })
}

/// The job behind a list entry. A started job is listed as
/// `<job>:<execution>` since RQ 2, the execution being a UUID in plain hex;
/// everywhere else the entry is the id, which may hold colons in RQ 1.
fn job_id(entry: &[u8], started: bool) -> &[u8] {
    if !started {
        return entry;
    }
    let Some(colon) = entry.iter().rposition(|b| *b == b':') else {
        return entry;
    };
    let execution = &entry[colon + 1..];
    if execution.len() == 32 && execution.iter().all(u8::is_ascii_hexdigit) {
        &entry[..colon]
    } else {
        entry
    }
}

/// The function in a job's description. A description the application wrote
/// itself has no such form and is not shown.
fn function_of(description: &str) -> String {
    let name = description.split('(').next().unwrap_or_default().trim();
    let is_path = !name.is_empty()
        && description.contains('(')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '<' | '>' | ':'));
    if is_path {
        name.to_string()
    } else {
        crate::masking::MASKED.to_string()
    }
}

/// A field that RQ compresses, or stored plain in an old version.
fn unpacked(cell: &CellValue) -> Vec<u8> {
    let raw = bytes(cell).unwrap_or_default();
    payload::inflate(&raw).unwrap_or(raw)
}

pub async fn detail(port: &dyn Port, at: &QueueRef, job: &Job) -> Result<Detail, ReadError> {
    let hash = job_key(at, &job.id);
    let size = port.read(&[cmd([b"HSTRLEN", &hash, b"data"])]).await?;
    let size = count(size.first()).unwrap_or(0).max(0) as usize;
    let mut fields = cmd([
        b"HMGET",
        &hash,
        b"created_at",
        b"enqueued_at",
        b"started_at",
        b"ended_at",
        b"status",
        b"worker_name",
        b"retries_left",
        b"exc_info",
        b"group_id",
    ]);
    if size <= payload::MAX_BYTES {
        fields.push(b"data".to_vec());
    }
    let results = at.key(&[b":results:", &job.id]);
    let kind = port.read(&[fields, cmd([b"TYPE", &results])]).await?;
    let values = kind.first().map(items).unwrap_or_default();
    let field = |i: usize| values.get(i).unwrap_or(&CellValue::Null);
    let mut detail = Detail {
        payload: if size <= payload::MAX_BYTES {
            Payload::from_bytes(unpacked(field(9)))
        } else {
            Payload::TooLarge(size)
        },
        ..Detail::default()
    };
    let old_trace = String::from_utf8_lossy(&unpacked(field(7))).into_owned();
    detail.trace = Some(old_trace).filter(|t| !t.trim().is_empty());
    // Results moved to a stream in RQ 1.12; the hash field stayed for a while.
    if kind.get(1).and_then(scalar).and_then(text).as_deref() == Some("stream") {
        let last = port
            .read(&[cmd([b"XREVRANGE", &results, b"+", b"-", b"COUNT", b"1"])])
            .await?;
        let entry = last
            .first()
            .and_then(|t| t.text(0, &["fields"]))
            .unwrap_or_default();
        let entry = json::members(&entry).unwrap_or_default();
        if let Some(trace) = json::member_text(&entry, "exc_string")
            .and_then(|t| payload::inflate(&payload::from_base64(&t)?))
        {
            detail.trace = Some(String::from_utf8_lossy(&trace).into_owned());
        }
        if let Some(value) =
            json::member_text(&entry, "return_value").and_then(|v| payload::from_base64(&v))
        {
            detail.result = Payload::from_bytes(value);
        }
    }
    detail.error = detail
        .trace
        .as_deref()
        .and_then(|t| t.trim_end().lines().next_back())
        .map(str::to_string);
    let time = |i: usize| text(field(i)).and_then(|t| iso_ms(&t));
    detail.time(Fact::Created, time(0));
    detail.time(Fact::Enqueued, time(1));
    detail.time(Fact::Due, job.due);
    detail.time(Fact::Started, time(2));
    detail.time(Fact::Finished, time(3));
    detail.fact(Fact::Status, text(field(4)));
    detail.fact(Fact::Worker, text(field(5)));
    Ok(detail)
}

pub fn refusal(_: &QueueRef, state: State, action: Action) -> Option<Refusal> {
    let fits = match action {
        Action::Retry => state == State::Failed,
        Action::Promote => state == State::Delayed,
        Action::Remove => {
            if matches!(state, State::Active | State::Stalled) {
                return Some(Refusal::HeldByWorker);
            }
            true
        }
        Action::Drain => true,
    };
    (!fits).then_some(Refusal::NotHere)
}

pub fn command(
    at: &QueueRef,
    state: State,
    action: Action,
    job: Option<&Job>,
    now: DateTime<Utc>,
) -> Result<Cmd, Refusal> {
    let queue = queue_key(at);
    let results = at.key(&[b":results:"]);
    let Some(job) = job else {
        return Ok(eval(EMPTY, &[queue], &[at.key(&[b":job:"]), results]));
    };
    let hash = job_key(at, &job.id);
    let mut dependents = hash.clone();
    dependents.extend_from_slice(b":dependents");
    // RQ writes this one with two colons.
    let dependencies = at.key(&[b":job::", &job.id, b":dependencies"]);
    if action == Action::Remove {
        let mut keys = vec![
            hash,
            queue,
            dependents,
            dependencies,
            at.key(&[b":results:", &job.id]),
            at.key(&[b":executions:", &job.id]),
        ];
        keys.extend(
            REGISTRIES
                .iter()
                .filter(|(state, _)| *state != State::Active)
                .map(|(_, part)| registry(at, part)),
        );
        return Ok(eval(DELETE, &keys, &[job.id.clone(), at.name.clone()]));
    }
    let (from, clear): (&[u8], &[u8]) = if state == State::Failed {
        (b"failed", b"1")
    } else {
        (b"scheduled", b"0")
    };
    Ok(eval(
        ENQUEUE,
        &[
            hash,
            registry(at, from),
            at.key(&[b":queues"]),
            queue.clone(),
            dependents,
            dependencies,
        ],
        &[
            job.id.clone(),
            now.format("%Y-%m-%dT%H:%M:%S%.6fZ")
                .to_string()
                .into_bytes(),
            queue,
            at.name.clone(),
            clear.to_vec(),
        ],
    ))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use std::io::Write;

    use super::super::port::fake::{FakePort, list, one, s, two};
    use super::super::{Outcome, outcomes};
    use super::*;

    fn at() -> QueueRef {
        QueueRef {
            library: Library::Rq,
            layout: Layout::Rq,
            prefix: b"rq".to_vec(),
            name: b"mail".to_vec(),
        }
    }

    fn zip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn a_description_gives_its_function_and_never_its_arguments() {
        assert_eq!(
            function_of("app.mail.send('ann@x.org', 4111)"),
            "app.mail.send"
        );
        assert_eq!(function_of("mail for ann@x.org"), "[masked]");
        assert_eq!(function_of("mail ann (4111)"), "[masked]");
    }

    #[test]
    fn only_an_execution_is_cut_off_a_job_id() {
        let run = b"mail:7:0123456789abcdef0123456789abcdef";
        assert_eq!(job_id(run, true), b"mail:7");
        assert_eq!(job_id(b"mail:7", true), b"mail:7");
        assert_eq!(job_id(run, false), run);
    }

    #[tokio::test]
    async fn a_lapsed_heartbeat_is_stalled_and_the_execution_is_cut_off() {
        let port = FakePort::default()
            .on("TIME", list(vec![s("1000"), s("0")]))
            .on(
                "ZRANGE rq:wip:mail 0 49 WITHSCORES",
                two(
                    ["member", "score"],
                    vec![
                        (s("a:0123456789abcdef0123456789abcdef"), s("900")),
                        (s("b:0123456789abcdef0123456789abcdee"), s("1100")),
                    ],
                ),
            )
            .on(
                "HMGET rq:job:a description created_at ended_at",
                list(vec![s("f(1)"), s("2026-01-01T00:00:00.000000Z")]),
            );
        let page = jobs(&port, &at(), State::Stalled, 0).await.unwrap();
        assert_eq!(page.jobs.len(), 1);
        assert_eq!(page.jobs[0].id, b"a".to_vec());
        assert!(page.jobs[0].stalled);
    }

    #[tokio::test]
    async fn a_pickle_stays_closed_and_the_trace_is_found_in_the_result() {
        let trace = "Traceback (most recent call last):\nValueError: ann";
        let packed = base64::engine::general_purpose::STANDARD.encode(zip(trace.as_bytes()));
        let port = FakePort::default()
            .on(
                "HMGET rq:job:a created_at enqueued_at started_at ended_at status worker_name retries_left exc_info group_id data",
                list(
                    std::iter::repeat_n(CellValue::Null, 9)
                        .chain([CellValue::Bytes(zip(b"\x80\x04abc."))])
                        .collect(),
                ),
            )
            .on("TYPE rq:results:a", one(s("stream")))
            .on(
                "XREVRANGE rq:results:a + - COUNT 1",
                two(
                    ["id", "fields"],
                    vec![(s("1-0"), s(&format!(r#"{{"type":"2","exc_string":"{packed}"}}"#)))],
                ),
            );
        let job = Job {
            id: b"a".to_vec(),
            ..Job::default()
        };
        let detail = detail(&port, &at(), &job).await.unwrap();
        assert_eq!(detail.payload, Payload::Pickle(6));
        assert_eq!(detail.trace.as_deref(), Some(trace));
        assert_eq!(detail.error.as_deref(), Some("ValueError: ann"));
    }

    #[test]
    fn each_script_has_the_keys_it_names() {
        let job = Job {
            id: b"a".to_vec(),
            ..Job::default()
        };
        let keys = |state, action| {
            let c = command(&at(), state, action, Some(&job), Utc::now()).unwrap();
            let n: usize = String::from_utf8(c[2].clone()).unwrap().parse().unwrap();
            c[3..3 + n].to_vec()
        };
        let retry = keys(State::Failed, Action::Retry);
        assert_eq!(retry[1], b"rq:failed:mail".to_vec());
        assert_eq!(retry[5], b"rq:job::a:dependencies".to_vec());
        assert_eq!(
            keys(State::Delayed, Action::Promote)[1],
            b"rq:scheduled:mail".to_vec()
        );
        let remove = keys(State::Failed, Action::Remove);
        assert!(!remove.contains(&b"rq:wip:mail".to_vec()) && remove.len() == 11);
        // The script looks at these two before it deletes.
        assert_eq!(remove[2], b"rq:job:a:dependents".to_vec());
        assert_eq!(remove[5], b"rq:executions:a".to_vec());
        assert!(DELETE.contains("EXISTS', KEYS[3], KEYS[6]"));
        assert_eq!(
            refusal(&at(), State::Active, Action::Remove),
            Some(Refusal::HeldByWorker)
        );
    }

    #[test]
    fn answers_are_read() {
        let replies: Vec<_> = [1, 0, -2].map(|n| one(CellValue::I64(n))).into();
        assert_eq!(
            outcomes(&at(), Action::Retry, &replies),
            [Outcome::Done, Outcome::NotFound, Outcome::Linked]
        );
        assert_eq!(
            outcomes(&at(), Action::Drain, &replies[1..2]),
            [Outcome::Done]
        );
    }
}
