//! Sidekiq 5 to 8. Queues are the lists `queue:<name>` named in the set
//! `queues`; `retry`, `schedule` and `dead` are sorted sets shared by all of
//! them. A job is its JSON text, wherever it sits.

use chrono::{DateTime, Utc};

use super::port::{Cmd, Port, bytes, cmd, count, items, number, pairs, server_ms, text};
use super::{
    Action, Detail, Fact, Job, Layout, Library, Pace, Page, Payload, Queue, QueueRef, Refusal,
    State, eval, from_head, from_tail, json, next_page, payload, unix_ms,
};
use crate::tool_read::ReadError;

/// The newest major version whose keys were checked.
const NEWEST: u32 = 8;

/// Members that mean code inside the application holds a uniqueness lock.
const UNIQUE: [&str; 6] = [
    "unique_for",
    "unique_until",
    "unique_digest",
    "lock",
    "lock_digest",
    "lock_args",
];

/// Take the job out of its set and queue its new text, as
/// `SortedEntry#retry` and `#add_to_queue` do in two steps.
const REQUEUE: &str = "if redis.call('ZREM', KEYS[1], ARGV[1]) == 0 then return 0 end
redis.call('SADD', KEYS[2], ARGV[3])
redis.call('LPUSH', KEYS[3], ARGV[2])
return 1";

/// `Queue#clear`. The sidekiq-unique-jobs gem also frees the lock of each job,
/// which only the application can do, so its queues are left alone.
const CLEAR: &str =
    "if redis.call('EXISTS', KEYS[3]) == 1 or redis.call('EXISTS', KEYS[4]) == 1 then return -2 end
local n = redis.call('LLEN', KEYS[1])
redis.call('DEL', KEYS[1])
redis.call('SREM', KEYS[2], ARGV[1])
return n";

fn set_key(at: &QueueRef, state: State) -> Option<Vec<u8>> {
    let part: &[u8] = match state {
        State::Retrying => b"retry",
        State::Delayed => b"schedule",
        State::Dead => b"dead",
        _ => return None,
    };
    Some(at.key(&[part]))
}

fn queue_key(at: &QueueRef, name: &[u8]) -> Vec<u8> {
    at.key(&[b"queue:", name])
}

fn major(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

/// Every queue under `prefix`, after one entry for the shared sets.
pub async fn overview(
    port: &dyn Port,
    prefix: &[u8],
    names: Vec<Vec<u8>>,
) -> Result<Vec<Queue>, ReadError> {
    let at = |name: &[u8], layout| QueueRef {
        library: Library::Sidekiq,
        layout,
        prefix: prefix.to_vec(),
        name: name.to_vec(),
    };
    let shared = at(b"", Layout::Sidekiq);
    let head = port
        .read(&[
            cmd([b"SMEMBERS", &shared.key(&[b"processes"])]),
            cmd([b"TIME"]),
        ])
        .await?;
    let processes: Vec<Vec<u8>> = head
        .first()
        .map(items)
        .unwrap_or_default()
        .iter()
        .filter_map(bytes)
        .collect();
    let today = server_ms(head.get(1))
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(|now| now.format("%Y-%m-%d").to_string());
    let reads: Vec<Cmd> = processes
        .iter()
        .map(|id| cmd([b"HMGET", &shared.key(&[id]), b"info", b"busy"]))
        .collect();
    let mut version: Option<String> = None;
    let mut busy = 0;
    for reply in port.read(&reads).await? {
        let fields = items(&reply);
        busy += fields.get(1).and_then(number).unwrap_or(0.0) as i64;
        let info = fields.first().and_then(text).unwrap_or_default();
        let found = json::members(&info).and_then(|info| json::member_text(&info, "version"));
        if found.as_deref().and_then(major) > version.as_deref().and_then(major) {
            version = found;
        }
    }
    if version
        .as_deref()
        .and_then(major)
        .is_some_and(|m| m > NEWEST)
    {
        return Ok(names
            .iter()
            .map(|name| Queue::new(at(name, Layout::Unknown), version.clone()))
            .collect());
    }

    let mut reads = vec![
        cmd([b"ZCARD", &shared.key(&[b"retry"])]),
        cmd([b"ZCARD", &shared.key(&[b"schedule"])]),
        cmd([b"ZCARD", &shared.key(&[b"dead"])]),
        cmd([b"GET", &shared.key(&[b"stat:processed"])]),
        cmd([b"GET", &shared.key(&[b"stat:failed"])]),
    ];
    if let Some(today) = &today {
        reads.push(cmd([
            b"GET",
            &shared.key(&[b"stat:processed:", today.as_bytes()]),
        ]));
        reads.push(cmd([
            b"GET",
            &shared.key(&[b"stat:failed:", today.as_bytes()]),
        ]));
    }
    let own = reads.len();
    reads.extend(
        names
            .iter()
            .map(|name| cmd([b"LLEN", &queue_key(&shared, name)])),
    );
    let replies = port.read(&reads).await?;
    let mut sets = Queue::new(shared, version.clone());
    sets.counts = vec![
        (State::Active, Some(busy)),
        (State::Retrying, count(replies.first())),
        (State::Delayed, count(replies.get(1))),
        (State::Dead, count(replies.get(2))),
    ];
    // Sidekiq drops the day's counter until the first job of the day.
    let day = |i: usize| today.as_ref().map(|_| count(replies.get(i)).unwrap_or(0));
    sets.pace = Pace::Totals {
        done: count(replies.get(3)),
        failed: count(replies.get(4)),
        done_today: day(5),
        failed_today: day(6),
    };
    let mut queues = vec![sets];
    for (i, name) in names.iter().enumerate() {
        let mut queue = Queue::new(at(name, Layout::Sidekiq), version.clone());
        queue.counts = vec![(State::Waiting, count(replies.get(own + i)))];
        queues.push(queue);
    }
    Ok(queues)
}

pub async fn jobs(
    port: &dyn Port,
    at: &QueueRef,
    state: State,
    offset: usize,
) -> Result<Page, ReadError> {
    if state == State::Active && at.is_shared() {
        return active(port, at).await;
    }
    if state == State::Waiting && !at.is_shared() {
        let list = queue_key(at, &at.name);
        let (from, to) = from_tail(offset);
        let replies = port.read(&[cmd([b"LRANGE", &list, &from, &to])]).await?;
        let mut jobs: Vec<Job> = replies
            .first()
            .map(items)
            .unwrap_or_default()
            .iter()
            .filter_map(bytes)
            .map(|entry| job_from(entry, None))
            .collect();
        jobs.reverse();
        return Ok(Page {
            next: next_page(offset, jobs.len()),
            jobs,
            note: None,
        });
    }
    let Some(set) = set_key(at, state) else {
        return Ok(Page::default());
    };
    let (from, to) = from_head(offset);
    let command: &[u8] = if state == State::Dead {
        b"ZREVRANGE"
    } else {
        b"ZRANGE"
    };
    let replies = port
        .read(&[cmd([command, &set, &from, &to, b"WITHSCORES"])])
        .await?;
    let jobs: Vec<Job> = replies
        .first()
        .map(pairs)
        .unwrap_or_default()
        .into_iter()
        .map(|(entry, score)| {
            // A score is the run time, or for a dead job when it died.
            let when = number(&score).and_then(unix_ms);
            let mut job = job_from(entry, when.filter(|_| state != State::Dead));
            if state == State::Dead {
                job.finished = when;
            }
            job
        })
        .collect();
    Ok(Page {
        next: next_page(offset, jobs.len()),
        jobs,
        note: None,
    })
}

/// What each live process says it is working on, refreshed every 10 seconds.
async fn active(port: &dyn Port, at: &QueueRef) -> Result<Page, ReadError> {
    let replies = port
        .read(&[cmd([b"SMEMBERS", &at.key(&[b"processes"])])])
        .await?;
    let reads: Vec<Cmd> = replies
        .first()
        .map(items)
        .unwrap_or_default()
        .iter()
        .filter_map(bytes)
        .map(|id| cmd([b"HGETALL", &at.key(&[&id, b":work"])]))
        .collect();
    let mut jobs = Vec::new();
    for reply in port.read(&reads).await? {
        for (_, work) in pairs(&reply) {
            let work = text(&work).unwrap_or_default();
            let entry = json::members(&work).and_then(|work| json::member_text(&work, "payload"));
            if let Some(entry) = entry {
                jobs.push(job_from(entry.into_bytes(), None));
            }
        }
    }
    Ok(Page {
        jobs,
        ..Page::default()
    })
}

fn time_of(job: &[(String, &str)], name: &str) -> Option<i64> {
    json::member(job, name)?.parse().ok().and_then(unix_ms)
}

/// `wrapped` is the class an ActiveJob wrapper runs.
fn name_of(job: &[(String, &str)]) -> Option<String> {
    json::member_text(job, "wrapped").or_else(|| json::member_text(job, "class"))
}

fn job_from(entry: Vec<u8>, due: Option<i64>) -> Job {
    let source = String::from_utf8_lossy(&entry).into_owned();
    let members = json::members(&source).unwrap_or_default();
    let message = json::member_text(&members, "error_message");
    let class = json::member_text(&members, "error_class");
    Job {
        id: json::member_text(&members, "jid")
            .unwrap_or_default()
            .into_bytes(),
        name: name_of(&members),
        created: time_of(&members, "created_at"),
        due,
        // The first failure sets `retry_count` to 0.
        attempts: json::member(&members, "retry_count")
            .and_then(|n| n.parse::<i64>().ok())
            .map(|n| n + 1),
        error: match (class, message) {
            (Some(class), Some(message)) => Some(format!("{class}: {message}")),
            (class, message) => class.or(message),
        },
        entry,
        ..Job::default()
    }
}

pub fn detail(job: &Job) -> Detail {
    let source = String::from_utf8_lossy(&job.entry).into_owned();
    let Some(members) = json::members(&source) else {
        return Detail {
            payload: Payload::from_bytes(job.entry.clone()),
            ..Detail::default()
        };
    };
    let mut detail = Detail {
        payload: json::member(&members, "args")
            .map(|args| Payload::from_bytes(args.as_bytes().to_vec()))
            .unwrap_or_default(),
        error: job.error.clone(),
        // Kept only for classes that ask for it with `backtrace`.
        trace: json::member_text(&members, "error_backtrace")
            .and_then(|packed| payload::inflate(&payload::from_base64(&packed)?))
            .and_then(|lines| serde_json::from_slice::<Vec<String>>(&lines).ok())
            .map(|lines| lines.join("\n")),
        ..Detail::default()
    };
    detail.fact(Fact::Origin, json::member_text(&members, "queue"));
    detail.time(Fact::Created, job.created);
    detail.time(Fact::Enqueued, time_of(&members, "enqueued_at"));
    detail.time(Fact::Due, job.due);
    detail.time(
        Fact::Finished,
        time_of(&members, "retried_at").or_else(|| time_of(&members, "failed_at")),
    );
    detail.fact(Fact::Attempts, job.attempts.map(|n| n.to_string()));
    detail
}

pub fn refusal(at: &QueueRef, state: State, action: Action) -> Option<Refusal> {
    if state == State::Active && action != Action::Drain {
        return Some(Refusal::HeldByWorker);
    }
    let fits = match action {
        Action::Retry => matches!(state, State::Retrying | State::Dead),
        Action::Promote => state == State::Delayed,
        Action::Remove => true,
        Action::Drain => !at.is_shared(),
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
    let queues = at.key(&[b"queues"]);
    let Some(job) = job else {
        return Ok(eval(
            CLEAR,
            &[
                queue_key(at, &at.name),
                queues,
                at.key(&[b"uniquejobs:digests"]),
                at.key(&[b"uniquejobs:expiring_digests"]),
            ],
            std::slice::from_ref(&at.name),
        ));
    };
    let source = String::from_utf8_lossy(&job.entry);
    let members = json::members(&source);
    // Its lock would outlive the job and keep the next one like it out.
    if members.as_ref().is_some_and(|members| {
        UNIQUE
            .iter()
            .any(|name| json::member_text(members, name).is_some_and(|v| v != "false"))
    }) {
        return Err(Refusal::UniqueLock);
    }
    if action == Action::Remove {
        return Ok(match set_key(at, state) {
            Some(set) => cmd([b"ZREM", &set, &job.entry]),
            None => cmd([b"LREM", &queue_key(at, &at.name), b"1", &job.entry]),
        });
    }
    let set = set_key(at, state).ok_or(Refusal::NotHere)?;
    let source = std::str::from_utf8(&job.entry).map_err(|_| Refusal::Unreadable)?;
    let members = json::members(source).ok_or(Refusal::Unreadable)?;
    let queue = json::member_text(&members, "queue").ok_or(Refusal::Unreadable)?;
    if queue.is_empty() || name_of(&members).is_none() {
        return Err(Refusal::Unreadable);
    }
    // Sidekiq 8 writes whole milliseconds, earlier versions seconds.
    let in_ms = json::member(&members, "created_at").is_some_and(|at| !at.contains('.'));
    let ms = now.timestamp_millis();
    let enqueued = if in_ms {
        ms.to_string()
    } else {
        format!("{}.{:03}", ms / 1000, ms % 1000)
    };
    let mut changes = vec![("at", None), ("enqueued_at", Some(enqueued))];
    if action == Action::Retry && json::member(&members, "retry_count").is_some_and(|n| n != "null")
    {
        // A retry by hand does not use up one of the job's own.
        let used: i64 = json::member(&members, "retry_count")
            .and_then(|n| n.parse().ok())
            .ok_or(Refusal::Unreadable)?;
        changes.push(("retry_count", Some((used - 1).to_string())));
    }
    let text = json::with_members(source, &changes).ok_or(Refusal::Unreadable)?;
    Ok(eval(
        REQUEUE,
        &[set, queues, queue_key(at, queue.as_bytes())],
        &[job.entry.clone(), text.into_bytes(), queue.into_bytes()],
    ))
}

#[cfg(test)]
mod tests {
    use sqlly_core::CellValue;

    use super::super::port::fake::{FakePort, list, one, s, two};
    use super::*;

    fn at(name: &str) -> QueueRef {
        QueueRef {
            library: Library::Sidekiq,
            layout: Layout::Sidekiq,
            prefix: Vec::new(),
            name: name.as_bytes().to_vec(),
        }
    }

    fn failed(extra: &str) -> Job {
        let text = format!(
            r#"{{"class":"Mail","args":[12345678901234567890123,"ann"],"queue":"low","jid":"j1","created_at":1700000000000,"retry_count":2,"error_class":"Net::ReadTimeout","error_message":"ann"{extra}}}"#
        );
        job_from(text.into_bytes(), None)
    }

    #[test]
    fn a_retry_moves_the_same_job_and_gives_back_its_attempt() {
        let job = failed("");
        assert_eq!((job.id_text().as_str(), job.attempts), ("j1", Some(3)));
        let now = DateTime::<Utc>::from_timestamp_millis(1_800_000_000_123).unwrap();
        let c = command(&at(""), State::Retrying, Action::Retry, Some(&job), now).unwrap();
        assert_eq!(
            c[3..6],
            [b"retry".to_vec(), b"queues".to_vec(), b"queue:low".to_vec()]
        );
        assert_eq!(c[6], job.entry);
        let text = String::from_utf8(c[7].clone()).unwrap();
        assert!(text.contains("12345678901234567890123") && text.contains("\"retry_count\":1"));
        assert!(text.contains("\"enqueued_at\":1800000000123"), "{text}");
    }

    #[test]
    fn a_job_with_a_uniqueness_lock_is_left_alone() {
        let job = failed(r#","lock_digest":"abc""#);
        for action in [Action::Retry, Action::Remove] {
            assert_eq!(
                command(&at(""), State::Dead, action, Some(&job), Utc::now()),
                Err(Refusal::UniqueLock)
            );
        }
        let job = failed(r#","unique_for":false"#);
        let c = command(&at(""), State::Dead, Action::Remove, Some(&job), Utc::now()).unwrap();
        assert_eq!(c, cmd([b"ZREM", b"dead", &job.entry]));
        let c = command(&at("low"), State::Waiting, Action::Drain, None, Utc::now()).unwrap();
        assert_eq!(c[2], b"4".to_vec());
        assert_eq!(c[5], b"uniquejobs:digests".to_vec());
    }

    #[test]
    fn what_is_not_a_job_is_not_requeued() {
        let job = job_from(b"oops".to_vec(), None);
        assert_eq!(
            command(
                &at(""),
                State::Delayed,
                Action::Promote,
                Some(&job),
                Utc::now()
            ),
            Err(Refusal::Unreadable)
        );
    }

    #[tokio::test]
    async fn a_newer_major_version_is_not_read() {
        let port = FakePort::default()
            .on("SMEMBERS processes", list(vec![s("h:1")]))
            .on(
                "HMGET h:1 info busy",
                list(vec![s(r#"{"version":"9.0.1"}"#), s("1")]),
            );
        let queues = overview(&port, b"", vec![b"low".to_vec()]).await.unwrap();
        assert_eq!(queues.len(), 1);
        assert_eq!(queues[0].at.layout, Layout::Unknown);
        assert_eq!(queues[0].version.as_deref(), Some("9.0.1"));
        assert!(queues[0].counts.is_empty());
    }

    #[tokio::test]
    async fn counts_and_scheduled_jobs_are_read() {
        let port = FakePort::default()
            .on("ZCARD retry", one(CellValue::I64(4)))
            .on("LLEN queue:low", one(CellValue::I64(9)))
            .on(
                "ZRANGE schedule 0 49 WITHSCORES",
                two(
                    ["member", "score"],
                    vec![(s(r#"{"class":"Mail","jid":"a"}"#), s("1700000000.25"))],
                ),
            );
        let queues = overview(&port, b"", vec![b"low".to_vec()]).await.unwrap();
        assert_eq!(queues[0].count(State::Retrying), Some(4));
        assert_eq!(queues[1].count(State::Waiting), Some(9));
        let page = jobs(&port, &at(""), State::Delayed, 0).await.unwrap();
        assert_eq!(page.jobs[0].due, Some(1_700_000_000_250));
        assert_eq!(page.jobs[0].name.as_deref(), Some("Mail"));
    }
}
