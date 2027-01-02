//! Celery over Kombu's Redis transport. A queue is a list named like the
//! queue, plus one per priority step; the sets `_kombu.binding.<exchange>`
//! name the queues. A message a worker took sits in `unacked` until done.

use sqlly_core::CellValue;

use super::port::{Cmd, Port, bytes, cmd, count, items, number, pairs, scalar, server_ms, text};
use super::{
    Action, Detail, Fact, Job, Layout, Library, PAGE, Page, PageNote, Payload, Queue, QueueRef,
    Refusal, State, eval, iso_ms, json, payload,
};
use crate::tool_read::ReadError;

/// Between a queue and its priority, and between the parts of a binding.
pub const SEP: &[u8] = b"\x06\x16";
/// Every step `priority_steps` can name for priorities 0 to 9. Kombu's default
/// is 0, 3, 6 and 9, and nothing in Redis says which are in use. Step 0 has no
/// suffix.
const STEPS: [&[u8]; 10] = [b"", b"1", b"2", b"3", b"4", b"5", b"6", b"7", b"8", b"9"];
/// Kombu's default `visibility_timeout`, after which a message goes back.
const VISIBILITY_SECONDS: i64 = 3600;

/// `Channel._purge`.
const PURGE: &str = "local n = 0
for i = 1, #KEYS do
  n = n + redis.call('LLEN', KEYS[i])
end
for i = 1, #KEYS do
  redis.call('DEL', KEYS[i])
end
return n";

fn step_keys(at: &QueueRef) -> Vec<Vec<u8>> {
    STEPS
        .iter()
        .map(|step| {
            if step.is_empty() {
                at.key(&[&at.name])
            } else {
                at.key(&[&at.name, SEP, step])
            }
        })
        .collect()
}

/// The queue in a member of a binding set: `routing key, pattern, queue`.
pub fn bound_queue(member: &[u8]) -> Option<&[u8]> {
    let at = member.windows(SEP.len()).rposition(|w| w == SEP)?;
    Some(&member[at + SEP.len()..]).filter(|queue| !queue.is_empty())
}

/// Exchanges Celery uses for its own control messages and events.
pub fn is_control(exchange: &[u8]) -> bool {
    exchange.ends_with(b"pidbox") || exchange == b"celeryev"
}

pub async fn overview(
    port: &dyn Port,
    prefix: &[u8],
    names: Vec<Vec<u8>>,
    results: usize,
) -> Result<Vec<Queue>, ReadError> {
    let at = |name: &[u8]| QueueRef {
        library: Library::Celery,
        layout: Layout::Celery,
        prefix: prefix.to_vec(),
        name: name.to_vec(),
    };
    let shared = at(b"");
    let now = server_ms(port.read(&[cmd([b"TIME"])]).await?.first()).map(|ms| ms / 1000);
    let mut reads = vec![cmd([b"HLEN", &shared.key(&[b"unacked"])])];
    if let Some(now) = now {
        let before = format!("({}", now - VISIBILITY_SECONDS);
        reads.push(cmd([
            b"ZCOUNT",
            &shared.key(&[b"unacked_index"]),
            b"-inf",
            before.as_bytes(),
        ]));
    }
    let replies = port.read(&reads).await?;
    let mut sets = Queue::new(shared, None);
    sets.counts = vec![
        (State::Active, count(replies.first())),
        (State::Stalled, count(replies.get(1))),
    ];
    if results > 0 {
        sets.counts.push((State::Failed, None));
    }
    let mut queues = vec![sets];
    for name in &names {
        let at = at(name);
        let keys = step_keys(&at);
        let kinds = port
            .read(
                &keys
                    .iter()
                    .map(|key| cmd([b"TYPE", key]))
                    .collect::<Vec<_>>(),
            )
            .await?;
        let mut queue = Queue::new(at, None);
        // An empty list does not exist, so `none` is a queue with no tasks. A
        // key of another type is not a queue, and its count is not known.
        let is = |i: usize, kind: &str| {
            kinds.get(i).and_then(scalar).and_then(text).as_deref() == Some(kind)
        };
        let known = (0..keys.len()).all(|i| is(i, "list") || is(i, "none"));
        let lists: Vec<Cmd> = keys
            .iter()
            .enumerate()
            .filter(|(i, _)| is(*i, "list"))
            .map(|(_, key)| cmd([b"LLEN", key]))
            .collect();
        let lengths = port.read(&lists).await?;
        let waiting: Option<i64> = lengths.iter().map(|n| count(Some(n))).sum();
        queue.counts = vec![(State::Waiting, waiting.filter(|_| known))];
        queues.push(queue);
    }
    Ok(queues)
}

pub async fn jobs(
    port: &dyn Port,
    at: &QueueRef,
    state: State,
    offset: usize,
    results: &[Vec<u8>],
) -> Result<Page, ReadError> {
    match (at.is_shared(), state) {
        (false, State::Waiting) => waiting(port, at, offset).await,
        (true, State::Active | State::Stalled) => unacked(port, at, state, offset).await,
        (true, State::Failed) => failed(port, results, offset).await,
        _ => Ok(Page::default()),
    }
}

/// The queue's lists joined in the order workers empty them. New messages
/// enter at the head, so the next one out is at the end of each.
async fn waiting(port: &dyn Port, at: &QueueRef, offset: usize) -> Result<Page, ReadError> {
    let keys = step_keys(at);
    let lengths = port
        .read(
            &keys
                .iter()
                .map(|key| cmd([b"LLEN", key]))
                .collect::<Vec<_>>(),
        )
        .await?;
    let (mut skip, mut room) = (offset as i64, PAGE as i64);
    let mut reads = Vec::new();
    let mut from = Vec::new();
    let mut total = 0;
    for (i, key) in keys.iter().enumerate() {
        let length = count(lengths.get(i)).unwrap_or(0);
        total += length;
        let here = (length - skip).clamp(0, room);
        if here > 0 {
            let (first, last) = (-(skip + here), -(skip + 1));
            reads.push(cmd([
                b"LRANGE",
                key,
                first.to_string().as_bytes(),
                last.to_string().as_bytes(),
            ]));
            from.push(key.clone());
        }
        room -= here;
        skip = (skip - length).max(0);
    }
    let mut jobs = Vec::new();
    for (reply, key) in port.read(&reads).await?.iter().zip(from) {
        let mut some: Vec<Job> = items(reply)
            .iter()
            .filter_map(bytes)
            .map(|entry| message(entry, &key))
            .collect();
        some.reverse();
        jobs.extend(some);
    }
    let end = offset + PAGE;
    Ok(Page {
        jobs,
        next: (total > end as i64).then_some(end),
        note: None,
    })
}

async fn unacked(
    port: &dyn Port,
    at: &QueueRef,
    state: State,
    offset: usize,
) -> Result<Page, ReadError> {
    let (from, to) = super::from_head(offset);
    let replies = port
        .read(&[
            cmd([b"TIME"]),
            cmd([
                b"ZRANGE",
                &at.key(&[b"unacked_index"]),
                &from,
                &to,
                b"WITHSCORES",
            ]),
        ])
        .await?;
    let now = server_ms(replies.first());
    let entries = replies.get(1).map(pairs).unwrap_or_default();
    let got = entries.len();
    let taken: Vec<(Vec<u8>, Option<i64>)> = entries
        .into_iter()
        .map(|(tag, score)| (tag, number(&score).map(|s| (s * 1000.0) as i64)))
        .collect();
    let held = at.key(&[b"unacked"]);
    let reads: Vec<Cmd> = taken
        .iter()
        .map(|(tag, _)| cmd([b"HGET", &held, tag]))
        .collect();
    let mut jobs = Vec::new();
    for (reply, (_, since)) in port.read(&reads).await?.iter().zip(taken) {
        // `[message, exchange, routing key]`; gone when just acknowledged.
        let Some(raw) = scalar(reply).and_then(text) else {
            continue;
        };
        let Some(inner) = first_element(&raw) else {
            continue;
        };
        let mut job = message(inner.into_bytes(), b"");
        job.stalled = matches!((now, since), (Some(now), Some(since))
            if now - since > VISIBILITY_SECONDS * 1000);
        jobs.push(job);
    }
    if state == State::Stalled {
        jobs.retain(|job| job.stalled);
    }
    Ok(Page {
        jobs,
        next: super::next_page(offset, got),
        note: None,
    })
}

/// The first element of a JSON array, as written.
fn first_element(array: &str) -> Option<String> {
    let items: Vec<serde_json::Value> = serde_json::from_str(array).ok()?;
    items.first().map(|first| first.to_string())
}

async fn failed(port: &dyn Port, results: &[Vec<u8>], offset: usize) -> Result<Page, ReadError> {
    let keys: Vec<&Vec<u8>> = results.iter().skip(offset).take(PAGE).collect();
    let kinds = port
        .read(
            &keys
                .iter()
                .map(|key| cmd([b"TYPE", key]))
                .collect::<Vec<_>>(),
        )
        .await?;
    let strings: Vec<&Vec<u8>> = keys
        .iter()
        .zip(&kinds)
        .filter(|(_, kind)| scalar(kind) == Some(&CellValue::String("string".into())))
        .map(|(key, _)| *key)
        .collect();
    let replies = port
        .read(
            &strings
                .iter()
                .map(|key| cmd([b"GET", key]))
                .collect::<Vec<_>>(),
        )
        .await?;
    let mut jobs = Vec::new();
    for (key, reply) in strings.into_iter().zip(&replies) {
        let raw = scalar(reply).and_then(text).unwrap_or_default();
        let Some(meta) = json::members(&raw) else {
            continue;
        };
        if json::member_text(&meta, "status").as_deref() != Some("FAILURE") {
            continue;
        }
        jobs.push(Job {
            id: json::member_text(&meta, "task_id")
                .unwrap_or_default()
                .into_bytes(),
            // Only with `result_extended`.
            name: json::member_text(&meta, "name"),
            finished: json::member_text(&meta, "date_done").and_then(|t| iso_ms(&t)),
            attempts: json::member(&meta, "retries").and_then(|n| n.parse().ok()),
            error: failure(&meta),
            key: key.clone(),
            entry: raw.into_bytes(),
            ..Job::default()
        });
    }
    let end = offset + PAGE;
    Ok(Page {
        jobs,
        next: (results.len() > end).then_some(end),
        note: Some(PageNote::FromScannedKeys),
    })
}

/// `{"exc_type": …, "exc_message": …}` as one line.
fn failure(meta: &[(String, &str)]) -> Option<String> {
    let result = json::member(meta, "result")?;
    let parts = json::members(result)?;
    let kind = json::member_text(&parts, "exc_type")?;
    Some(match json::member_text(&parts, "exc_message") {
        Some(message) => format!("{kind}: {message}"),
        None => kind,
    })
}

fn message(entry: Vec<u8>, key: &[u8]) -> Job {
    let source = String::from_utf8_lossy(&entry).into_owned();
    let members = json::members(&source).unwrap_or_default();
    let headers = json::member(&members, "headers")
        .and_then(json::members)
        .unwrap_or_default();
    Job {
        id: json::member_text(&headers, "id")
            .unwrap_or_default()
            .into_bytes(),
        name: json::member_text(&headers, "task"),
        due: json::member_text(&headers, "eta").and_then(|t| iso_ms(&t)),
        attempts: json::member(&headers, "retries").and_then(|n| n.parse().ok()),
        key: key.to_vec(),
        entry,
        ..Job::default()
    }
}

pub fn detail(job: &Job) -> Detail {
    let source = String::from_utf8_lossy(&job.entry).into_owned();
    let members = json::members(&source).unwrap_or_default();
    let mut detail = Detail {
        error: job.error.clone(),
        ..Detail::default()
    };
    if json::member(&members, "status").is_some() {
        detail.trace = json::member_text(&members, "traceback");
        detail.result = json::member(&members, "result")
            .map(|r| Payload::from_bytes(r.as_bytes().to_vec()))
            .unwrap_or_default();
        // With `result_extended`, what the task was called with.
        if let (Some(args), Some(kwargs)) = (
            json::member(&members, "args"),
            json::member(&members, "kwargs"),
        ) {
            detail.payload = Payload::from_bytes(
                format!("{{\"args\":{args},\"kwargs\":{kwargs}}}").into_bytes(),
            );
        }
        detail.time(Fact::Finished, job.finished);
        detail.fact(Fact::Worker, json::member_text(&members, "worker"));
        detail.fact(Fact::Origin, json::member_text(&members, "queue"));
        detail.fact(Fact::Parent, json::member_text(&members, "parent_id"));
        return detail;
    }
    let part = |name: &str| {
        json::member(&members, name)
            .and_then(json::members)
            .unwrap_or_default()
    };
    let (headers, properties) = (part("headers"), part("properties"));
    let body = json::member_text(&members, "body").unwrap_or_default();
    let body = if json::member_text(&properties, "body_encoding").as_deref() == Some("base64") {
        payload::from_base64(&body).unwrap_or_default()
    } else {
        body.into_bytes()
    };
    let kind = json::member_text(&members, "content-type").unwrap_or_default();
    detail.payload = if kind.contains("python-serialize") || kind.contains("pickle") {
        // By its name, whatever its first bytes say.
        Payload::Pickle(body.len())
    } else {
        Payload::from_bytes(body)
    };
    // Protocol 1 kept the task in the body; its headers name none.
    let protocol = if json::member(&headers, "task").is_some() {
        "2"
    } else {
        "1"
    };
    detail.fact(Fact::Protocol, Some(protocol.to_string()));
    detail.time(Fact::Due, job.due);
    detail.fact(Fact::Attempts, job.attempts.map(|n| n.to_string()));
    detail.fact(
        Fact::Priority,
        json::member_text(&properties, "priority").filter(|p| p != "0"),
    );
    detail.fact(Fact::Origin, json::member_text(&headers, "origin"));
    detail.fact(Fact::Parent, json::member_text(&headers, "parent_id"));
    detail
}

pub fn refusal(at: &QueueRef, state: State, action: Action) -> Option<Refusal> {
    match action {
        Action::Retry => Some(if state == State::Failed {
            Refusal::NoMessage
        } else {
            Refusal::NotHere
        }),
        Action::Promote if matches!(state, State::Active | State::Stalled) => {
            Some(Refusal::HeldByWorker)
        }
        Action::Promote => Some(Refusal::NotHere),
        Action::Remove if matches!(state, State::Active | State::Stalled) => {
            Some(Refusal::HeldByWorker)
        }
        Action::Remove => (state != State::Waiting).then_some(Refusal::NotHere),
        Action::Drain => at.is_shared().then_some(Refusal::NotHere),
    }
}

pub fn command(at: &QueueRef, action: Action, job: Option<&Job>) -> Result<Cmd, Refusal> {
    match (action, job) {
        (Action::Drain, None) => Ok(eval(PURGE, &step_keys(at), &[])),
        // The exact message, once, in the list it was read from.
        (Action::Remove, Some(job)) if !job.key.is_empty() => {
            Ok(cmd([b"LREM", &job.key, b"1", &job.entry]))
        }
        _ => Err(Refusal::NotHere),
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::super::port::fake::{FakePort, list, one, s, two};
    use super::*;

    fn at(name: &str) -> QueueRef {
        QueueRef {
            library: Library::Celery,
            layout: Layout::Celery,
            prefix: Vec::new(),
            name: name.as_bytes().to_vec(),
        }
    }

    fn task(body: &[u8], kind: &str) -> String {
        let body = base64::engine::general_purpose::STANDARD.encode(body);
        format!(
            r#"{{"body":"{body}","content-type":"{kind}","headers":{{"task":"app.send","id":"t1","eta":"2026-01-01T00:00:00+00:00","retries":0,"argsrepr":"('ann',)"}},"properties":{{"body_encoding":"base64","priority":0}}}}"#
        )
    }

    #[test]
    fn bindings_name_their_queue() {
        assert_eq!(bound_queue(b"mail\x06\x16\x06\x16mail"), Some(&b"mail"[..]));
        assert_eq!(bound_queue(b"plain"), None);
        assert!(is_control(b"celery.pidbox") && is_control(b"celeryev") && !is_control(b"celery"));
    }

    #[test]
    fn a_json_body_is_decoded_and_a_pickled_one_is_not() {
        let job = message(
            task(br#"[["ann"],{},{}]"#, "application/json").into_bytes(),
            b"mail",
        );
        assert_eq!(
            (job.id_text().as_str(), job.name.as_deref()),
            ("t1", Some("app.send"))
        );
        assert!(job.due.is_some());
        assert_eq!(
            detail(&job).payload,
            Payload::Json(r#"[["ann"],{},{}]"#.into())
        );
        let job = message(
            task(b"\x80\x04x.", "application/x-python-serialize").into_bytes(),
            b"mail",
        );
        assert_eq!(detail(&job).payload, Payload::Pickle(4));
    }

    #[tokio::test]
    async fn pages_run_across_the_priority_lists() {
        let port = FakePort::default()
            .on("LLEN mail", one(CellValue::I64(1)))
            .on("LLEN \"mail\\x06\\x163\"", one(CellValue::I64(60)))
            .on("LRANGE mail -1 -1", list(vec![s("{}")]))
            .on(
                "LRANGE \"mail\\x06\\x163\" -49 -1",
                list(vec![s("{}"), s("{\"headers\":{\"id\":\"next\"}}")]),
            );
        let page = jobs(&port, &at("mail"), State::Waiting, 0, &[])
            .await
            .unwrap();
        assert_eq!(page.jobs.len(), 3);
        assert_eq!(page.jobs[1].id, b"next".to_vec());
        assert_eq!(page.jobs[1].key, b"mail\x06\x163".to_vec());
        assert_eq!(page.next, Some(50));
        jobs(&port, &at("mail"), State::Waiting, 50, &[])
            .await
            .unwrap();
        assert!(
            port.sent
                .lock()
                .unwrap()
                .contains(&"LRANGE \"mail\\x06\\x163\" -60 -50".to_string())
        );
    }

    #[tokio::test]
    async fn every_priority_step_is_counted_and_drained() {
        let port = FakePort::default()
            .on("TYPE mail", one(s("list")))
            .on("LLEN mail", one(CellValue::I64(2)))
            .on("TYPE \"mail\\x06\\x165\"", one(s("list")))
            .on("LLEN \"mail\\x06\\x165\"", one(CellValue::I64(3)))
            .on("TYPE other", one(s("hash")));
        let names = vec![b"mail".to_vec(), b"other".to_vec()];
        let queues = overview(&port, b"", names, 0).await.unwrap();
        assert_eq!(queues[1].count(State::Waiting), Some(5));
        assert_eq!(queues[2].count(State::Waiting), None, "not a queue");
        let drain = command(&at("mail"), Action::Drain, None).unwrap();
        assert!(drain.contains(&b"mail\x06\x165".to_vec()));
    }

    #[tokio::test]
    async fn a_message_held_too_long_is_stalled() {
        let held = format!("[{},\"\",\"mail\"]", task(b"[]", "application/json"));
        let port = FakePort::default()
            .on("TIME", list(vec![s("10000"), s("0")]))
            .on(
                "ZRANGE unacked_index 0 49 WITHSCORES",
                two(
                    ["member", "score"],
                    vec![(s("a"), s("100.5")), (s("b"), s("9999"))],
                ),
            )
            .on("HGET unacked a", one(s(&held)))
            .on("HGET unacked b", one(s(&held)));
        let page = jobs(&port, &at(""), State::Stalled, 0, &[]).await.unwrap();
        assert_eq!(page.jobs.len(), 1);
        assert_eq!(page.jobs[0].name.as_deref(), Some("app.send"));
        assert_eq!(
            refusal(&at(""), State::Stalled, Action::Remove),
            Some(Refusal::HeldByWorker)
        );
    }

    #[tokio::test]
    async fn only_failures_are_listed_from_results() {
        let port = FakePort::default()
            .on("TYPE celery-task-meta-1", one(s("string")))
            .on("TYPE celery-task-meta-2", one(s("string")))
            .on(
                "GET celery-task-meta-1",
                one(s(r#"{"status":"FAILURE","task_id":"1","result":{"exc_type":"KeyError","exc_message":["ann"]},"traceback":"T"}"#)),
            )
            .on("GET celery-task-meta-2", one(s(r#"{"status":"SUCCESS","task_id":"2"}"#)));
        let keys = [
            b"celery-task-meta-1".to_vec(),
            b"celery-task-meta-2".to_vec(),
        ];
        let page = jobs(&port, &at(""), State::Failed, 0, &keys).await.unwrap();
        assert_eq!(page.jobs.len(), 1);
        assert_eq!(page.jobs[0].error.as_deref(), Some("KeyError: [\"ann\"]"));
        assert_eq!(detail(&page.jobs[0]).trace.as_deref(), Some("T"));
        assert_eq!(page.note, Some(PageNote::FromScannedKeys));
    }
}
