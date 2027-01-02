//! Which queues a database holds. The well-known keys are asked for by name;
//! the rest come from one bounded walk of the key space, never `KEYS`. A key
//! that looks right is a lead only: its queue is listed after its own keys
//! have the types, and its meta the version, that a library writes.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::port::{Cmd, Port, bytes, cmd, count, items, scalar, scalar_text, text};
use super::{Layout, Library, Queue, QueueRef, bull, celery, join, json, rq, sidekiq};
use crate::tool_read::ReadError;

/// Keys examined per step of the walk.
const BUDGET: usize = 10_000;
/// Possible BullMQ and Bull queues checked per step.
const MAX_BASES: usize = 200;
/// Of those, how many may rest on nothing but hashes that look like jobs.
const MAX_WEAK: usize = 20;
/// Celery results remembered.
const MAX_RESULTS: usize = 500;
const PROBE_BATCH: usize = 20;
/// Names read from one set. Any application may have a huge set of this name.
const MAX_NAMES: i64 = 1_000;

const BINDING: &[u8] = b"_kombu.binding.";
const RESULT: &[u8] = b"celery-task-meta-";

/// The keys of a BullMQ or Bull queue and their types.
static PARTS: [(&[u8], &str); 13] = [
    (b"meta", "hash"),
    (b"id", "string"),
    (b"wait", "list"),
    (b"active", "list"),
    (b"paused", "list"),
    (b"completed", "zset"),
    (b"failed", "zset"),
    (b"delayed", "zset"),
    (b"events", "stream"),
    (b"prioritized", "zset"),
    (b"waiting-children", "zset"),
    (b"marker", "zset"),
    (b"stalled-check", "string"),
];
/// The first of [`PARTS`], enough to tell the layouts apart.
const PROBED: usize = 9;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Discovery {
    pub queues: Vec<Queue>,
    /// Vector set keys met on the walk.
    pub vector_sets: Vec<Vec<u8>>,
    /// Celery result keys met on the walk.
    pub results: Vec<Vec<u8>>,
    pub scanned: usize,
    /// Where the walk goes on; `None` when it saw every key.
    pub cursor: Option<String>,
    /// More possible queues were met than are checked in one step.
    pub skipped: usize,
    /// The server says it is a replica, so nothing can be changed here.
    pub replica: bool,
    seen: HashSet<Vec<u8>>,
}

/// Sets of queue names by library and prefix.
type Families = BTreeMap<(Library, Vec<u8>), BTreeSet<Vec<u8>>>;

/// Look for queues, or go on from where `before` stopped.
pub async fn discover(port: &dyn Port, before: Option<Discovery>) -> Result<Discovery, ReadError> {
    let first = before.is_none();
    let mut found = before.unwrap_or_default();
    let budget = BUDGET.to_string();
    let mut scan = cmd([b"SQLLY.KEYS", b"*", budget.as_bytes()]);
    if let Some(cursor) = &found.cursor {
        scan.push(cursor.clone().into_bytes());
    }
    let page = port.read(&[scan]).await?;
    let mut keys: Vec<(Vec<u8>, String)> = Vec::new();
    found.cursor = None;
    if let Some(page) = page.first() {
        for (i, row) in page.rows.iter().enumerate() {
            if let (Some(key), Some(kind)) = (row.first().and_then(bytes), page.text(i, &["type"]))
            {
                keys.push((key, kind));
            }
        }
        let complete = page.rows.is_empty()
            || page.cell(0, &["complete"]) == Some(&sqlly_core::CellValue::Bool(true));
        if !complete {
            found.cursor = page.text(0, &["cursor"]).filter(|c| c != "0");
        }
    }
    found.scanned += keys.len();

    let mut leads = Leads::default();
    for (key, kind) in &keys {
        leads.add(key, kind);
    }
    if first {
        found.replica = is_replica(port).await?;
        // These may lie past the first step of the walk.
        leads.name_sets.insert(b"queues".to_vec());
        leads.name_sets.insert(b"rq:queues".to_vec());
        leads.bindings.insert(join(&[BINDING, b"celery"]));
    }
    let room = MAX_RESULTS.saturating_sub(found.results.len());
    found.results.extend(leads.results.into_iter().take(room));
    for key in leads.vector_sets {
        if !found.vector_sets.contains(&key) {
            found.vector_sets.push(key);
        }
    }

    let mut bases: Vec<Vec<u8>> = leads.bases.into_iter().collect();
    let mut weak: Vec<(Vec<u8>, usize)> = leads.weak.into_iter().collect();
    weak.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    bases.extend(weak.into_iter().take(MAX_WEAK).map(|(base, _)| base));
    let mut fresh = HashSet::new();
    bases.retain(|base| !found.seen.contains(base) && fresh.insert(base.clone()));
    found.skipped += bases.len().saturating_sub(MAX_BASES);
    bases.truncate(MAX_BASES);
    found.seen.extend(bases.iter().cloned());
    let mut queues = bull_queues(port, &bases).await?;

    let mut families = Families::new();
    found.skipped += name_sets(port, &leads.name_sets, &mut families).await?;
    found.skipped += bindings(port, &leads.bindings, &mut families).await?;
    // A family read again gets all of its names, old and new.
    for queue in &found.queues {
        let family = (queue.at.library, queue.at.prefix.clone());
        if let Some(names) = families.get_mut(&family)
            && !queue.at.is_shared()
        {
            names.insert(queue.at.name.clone());
        }
    }
    queues.extend(read_families(port, families, found.results.len()).await?);
    merge(&mut found.queues, queues);
    Ok(found)
}

/// Count the queues already found once more, without a new walk.
pub async fn recount(port: &dyn Port, mut found: Discovery) -> Result<Discovery, ReadError> {
    let mut families = Families::new();
    let mut fresh = Vec::new();
    for queue in &found.queues {
        if matches!(queue.at.library, Library::BullMq | Library::Bull) {
            let base = join(&[&queue.at.prefix[..], b":", &queue.at.name]);
            let again = bull_queues(port, &[base]).await?;
            if again.is_empty() {
                // Its last key went with its last job.
                let mut gone = queue.clone();
                gone.counts.iter_mut().for_each(|(_, n)| *n = Some(0));
                fresh.push(gone);
            }
            fresh.extend(again);
        } else {
            let names = families
                .entry((queue.at.library, queue.at.prefix.clone()))
                .or_default();
            if !queue.at.is_shared() {
                names.insert(queue.at.name.clone());
            }
        }
    }
    fresh.extend(read_families(port, families, found.results.len()).await?);
    merge(&mut found.queues, fresh);
    Ok(found)
}

/// The queue a person named: `mail`, or its key as in `bull:mail`.
pub async fn find(port: &dyn Port, name: &str) -> Result<Vec<Queue>, ReadError> {
    let name = name.trim().trim_end_matches(':').as_bytes();
    if name.is_empty() {
        return Ok(Vec::new());
    }
    let mut bases: Vec<Vec<u8>> = Vec::new();
    if name.contains(&b':') {
        bases.push(name.to_vec());
    }
    bases.push(join(&[b"bull:", name]));
    bases.push(join(&[b"{bull}:", name]));
    let queues = bull_queues(port, &bases).await?;
    if !queues.is_empty() {
        return Ok(queues);
    }
    let kinds = port
        .read(&[
            cmd([b"TYPE", &join(&[b"rq:queue:", name])]),
            cmd([b"TYPE", &join(&[b"queue:", name])]),
            cmd([b"TYPE", name]),
        ])
        .await?;
    let is_list = |i: usize| scalar_text(kinds.get(i)).as_deref() == Some("list");
    let mut families = Families::new();
    let mut add = |library, prefix: &[u8]| {
        families.insert((library, prefix.to_vec()), BTreeSet::from([name.to_vec()]));
    };
    if is_list(0) {
        add(Library::Rq, b"rq");
    }
    if is_list(1) && holds_sidekiq_job(port, &join(&[b"queue:", name])).await? {
        add(Library::Sidekiq, b"");
    }
    if is_list(2) {
        let last = port.read(&[cmd([b"LINDEX", name, b"-1"])]).await?;
        let last = scalar_text(last.first()).unwrap_or_default();
        let is_message = json::members(&last).is_some_and(|m| {
            ["body", "headers", "properties"]
                .iter()
                .all(|part| json::member(&m, part).is_some())
        });
        if is_message {
            add(Library::Celery, b"");
        }
    }
    read_families(port, families, 0).await
}

/// Put `fresh` in the list, in place of older readings of the same queues.
pub fn merge(queues: &mut Vec<Queue>, fresh: Vec<Queue>) {
    let same = |a: &QueueRef, b: &QueueRef| {
        (&a.prefix, &a.name) == (&b.prefix, &b.name) && {
            // One BullMQ or Bull queue can be upgraded to the other.
            let bull = |l| matches!(l, Library::BullMq | Library::Bull);
            a.library == b.library || (bull(a.library) && bull(b.library))
        }
    };
    queues.retain(|old| !fresh.iter().any(|new| same(&old.at, &new.at)));
    queues.extend(fresh);
    queues.sort_by(|a, b| {
        (a.at.library, &a.at.prefix, &a.at.name).cmp(&(b.at.library, &b.at.prefix, &b.at.name))
    });
}

/// What the walk's keys point at.
#[derive(Default)]
struct Leads {
    bases: BTreeSet<Vec<u8>>,
    weak: BTreeMap<Vec<u8>, usize>,
    name_sets: BTreeSet<Vec<u8>>,
    bindings: BTreeSet<Vec<u8>>,
    results: Vec<Vec<u8>>,
    vector_sets: Vec<Vec<u8>>,
}

impl Leads {
    fn add(&mut self, key: &[u8], kind: &str) {
        if kind.eq_ignore_ascii_case("vectorset") {
            self.vector_sets.push(key.to_vec());
            return;
        }
        if kind == "string" && key.starts_with(RESULT) {
            self.results.push(key.to_vec());
            return;
        }
        if kind == "set" {
            if key.windows(BINDING.len()).any(|w| w == BINDING) {
                self.bindings.insert(key.to_vec());
            } else if key == b"queues" || key.ends_with(b":queues") {
                self.name_sets.insert(key.to_vec());
            }
        }
        let Some(colon) = key.iter().rposition(|b| *b == b':') else {
            return;
        };
        let (base, last) = (&key[..colon], &key[colon + 1..]);
        // A queue has a prefix, so its base holds a colon as well.
        if !base.contains(&b':') || last.is_empty() {
            return;
        }
        if PARTS.iter().any(|(part, k)| *part == last && *k == kind) {
            self.bases.insert(base.to_vec());
        } else if kind == "hash"
            && (last.iter().all(u8::is_ascii_digit)
                || std::str::from_utf8(last).is_ok_and(|id| uuid::Uuid::parse_str(id).is_ok()))
        {
            *self.weak.entry(base.to_vec()).or_default() += 1;
        }
    }
}

async fn is_replica(port: &dyn Port) -> Result<bool, ReadError> {
    match port.read(&[cmd([b"INFO", b"replication"])]).await {
        Ok(replies) => Ok(replies.first().is_some_and(|info| {
            (0..info.rows.len()).any(|i| {
                info.text(i, &["key"]).as_deref() == Some("role")
                    && matches!(
                        info.text(i, &["value"]).as_deref(),
                        Some("slave" | "replica")
                    )
            })
        })),
        Err(ReadError::Cancelled) => Err(ReadError::Cancelled),
        // Not every user may run INFO; the server still refuses writes.
        Err(_) => Ok(false),
    }
}

/// Of `bases`, the ones that are BullMQ or Bull queues, counted.
async fn bull_queues(port: &dyn Port, bases: &[Vec<u8>]) -> Result<Vec<Queue>, ReadError> {
    let mut queues = Vec::new();
    for batch in bases.chunks(PROBE_BATCH) {
        let probes: Vec<Cmd> = batch
            .iter()
            .flat_map(|base| {
                PARTS[..PROBED]
                    .iter()
                    .map(move |(part, _)| cmd([b"TYPE", &join(&[base, &b":"[..], part])]))
            })
            .collect();
        let kinds: Vec<String> = port
            .read(&probes)
            .await?
            .iter()
            .map(|reply| scalar_text(Some(reply)).unwrap_or_default())
            .collect();
        for (base, kinds) in batch.iter().zip(kinds.chunks(PROBED)) {
            let mut meta = (None, false);
            if kinds[0] == "hash" {
                let key = join(&[base, &b":meta"[..]]);
                let reply = port
                    .read(&[cmd([b"HMGET", &key, b"version", b"opts.maxLenEvents"])])
                    .await?;
                let fields = reply.first().map(items).unwrap_or_default();
                meta = (
                    fields.first().and_then(text),
                    fields.get(1).and_then(text).is_some(),
                );
            }
            let Some((library, layout)) = classify(kinds, meta.0.as_deref(), meta.1) else {
                continue;
            };
            let colon = base.iter().rposition(|b| *b == b':').unwrap_or(0);
            let at = QueueRef {
                library,
                layout,
                prefix: base[..colon].to_vec(),
                name: base.get(colon + 1..).unwrap_or_default().to_vec(),
            };
            let mut queue = Queue::new(at, meta.0);
            if layout != Layout::Unknown {
                match bull::overview(port, &mut queue).await {
                    Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
                    Err(e) => queue.error = Some(message(e)),
                    Ok(()) => {}
                }
            }
            queues.push(queue);
        }
    }
    Ok(queues)
}

/// The library and layout behind the types of [`PARTS`] and the meta hash.
fn classify(
    kinds: &[String],
    version: Option<&str>,
    has_events_cap: bool,
) -> Option<(Library, Layout)> {
    let is = |at: usize| kinds.get(at).map(String::as_str) == Some(PARTS[at].1);
    if let Some(version) = version {
        // `bullmq:5.12.0`, or another library's name such as BullMQ Pro's.
        let layout = match version.split_once(':') {
            Some(("bullmq", number)) => match number.split('.').next() {
                Some("5") => Layout::BullMq5,
                Some("6") => Layout::BullMq6,
                _ => Layout::Unknown,
            },
            Some(_) => Layout::Unknown,
            // Some application's own `meta` hash.
            None => return None,
        };
        return Some((Library::BullMq, layout));
    }
    if is(0) {
        return (has_events_cap || is(8)).then_some((Library::BullMq, Layout::BullMqOld));
    }
    if !is(1) || is(8) {
        return None;
    }
    // Bull before 3 kept finished jobs in plain sets.
    if kinds[5] == "set" || kinds[6] == "set" {
        return Some((Library::Bull, Layout::Unknown));
    }
    (2..=7).any(is).then_some((Library::Bull, Layout::Bull))
}

/// Whether the next job in the list is Sidekiq's. Resque uses the same names
/// for its queues; its jobs have a class and no `jid`.
async fn holds_sidekiq_job(port: &dyn Port, list: &[u8]) -> Result<bool, ReadError> {
    let last = port.read(&[cmd([b"LINDEX", list, b"-1"])]).await?;
    let last = scalar_text(last.first()).unwrap_or_default();
    Ok(json::members(&last).is_some_and(|job| {
        ["class", "jid"]
            .iter()
            .all(|part| json::member(&job, part).is_some())
    }))
}

/// Read the sets named `…queues`, of RQ and Sidekiq. Returns how many were
/// too large to read.
async fn name_sets(
    port: &dyn Port,
    keys: &BTreeSet<Vec<u8>>,
    families: &mut Families,
) -> Result<usize, ReadError> {
    let (sets, skipped) = members(port, keys).await?;
    for (key, members) in sets {
        let owner = &key[..key.len() - b"queues".len()];
        let rq_prefix = join(&[owner, b"queue:"]);
        if !owner.is_empty() && members.iter().all(|m| m.starts_with(&rq_prefix)) {
            let names = members.iter().map(|m| m[rq_prefix.len()..].to_vec());
            families
                .entry((Library::Rq, owner[..owner.len() - 1].to_vec()))
                .or_default()
                .extend(names);
            continue;
        }
        // Any application may have a set of this name: ask for Sidekiq's own.
        let own = |part: &[u8]| cmd([b"TYPE", &join(&[owner, part])]);
        let mut probes = vec![
            own(b"stat:processed"),
            own(b"processes"),
            own(b"retry"),
            own(b"schedule"),
            own(b"dead"),
        ];
        let first_queue = probes.len();
        probes.extend(
            members
                .iter()
                .take(20)
                .map(|m| own(&join(&[b"queue:", &m[..]]))),
        );
        let kinds: Vec<String> = port
            .read(&probes)
            .await?
            .iter()
            .map(|reply| scalar_text(Some(reply)).unwrap_or_default())
            .collect();
        let filled = kinds[first_queue..].iter().position(|k| k == "list");
        let is_sidekiq = match filled.and_then(|i| members.get(i)) {
            Some(name) => {
                holds_sidekiq_job(port, &join(&[owner, &b"queue:"[..], &name[..]])).await?
            }
            // Resque keeps `stat:processed` too, always behind a namespace.
            None => {
                kinds[1] == "set"
                    || kinds[2..first_queue].iter().any(|k| k == "zset")
                    || (owner.is_empty() && kinds[0] == "string")
            }
        };
        if is_sidekiq {
            families
                .entry((Library::Sidekiq, owner.to_vec()))
                .or_default()
                .extend(members);
        }
    }
    Ok(skipped)
}

async fn bindings(
    port: &dyn Port,
    keys: &BTreeSet<Vec<u8>>,
    families: &mut Families,
) -> Result<usize, ReadError> {
    let (sets, skipped) = members(port, keys).await?;
    for (key, members) in sets {
        let Some(at) = key.windows(BINDING.len()).position(|w| w == BINDING) else {
            continue;
        };
        if celery::is_control(&key[at + BINDING.len()..]) {
            continue;
        }
        let names = members
            .iter()
            .filter_map(|m| celery::bound_queue(m))
            .map(<[u8]>::to_vec);
        families
            .entry((Library::Celery, key[..at].to_vec()))
            .or_default()
            .extend(names);
    }
    Ok(skipped)
}

/// A set's key and its members.
type Members = (Vec<u8>, Vec<Vec<u8>>);

/// The members of the keys that are sets and have any, and how many sets
/// were left out because they are too large.
async fn members(
    port: &dyn Port,
    keys: &BTreeSet<Vec<u8>>,
) -> Result<(Vec<Members>, usize), ReadError> {
    let kinds = port
        .read(
            &keys
                .iter()
                .map(|key| cmd([b"TYPE", key]))
                .collect::<Vec<_>>(),
        )
        .await?;
    let sets: Vec<&Vec<u8>> = keys
        .iter()
        .zip(&kinds)
        .filter(|(_, kind)| scalar(kind).and_then(text).as_deref() == Some("set"))
        .map(|(key, _)| key)
        .collect();
    let sizes = port
        .read(
            &sets
                .iter()
                .map(|key| cmd([b"SCARD", key]))
                .collect::<Vec<_>>(),
        )
        .await?;
    let all = sets.len();
    let sets: Vec<&Vec<u8>> = sets
        .into_iter()
        .zip(&sizes)
        .filter(|(_, size)| count(Some(size)).is_some_and(|n| n <= MAX_NAMES))
        .map(|(key, _)| key)
        .collect();
    let skipped = all - sets.len();
    let replies = port
        .read(
            &sets
                .iter()
                .map(|key| cmd([b"SMEMBERS", key]))
                .collect::<Vec<_>>(),
        )
        .await?;
    let read = sets
        .into_iter()
        .zip(&replies)
        .map(|(key, reply)| (key.clone(), items(reply).iter().filter_map(bytes).collect()))
        .filter(|(_, members): &Members| !members.is_empty())
        .collect();
    Ok((read, skipped))
}

async fn read_families(
    port: &dyn Port,
    families: Families,
    results: usize,
) -> Result<Vec<Queue>, ReadError> {
    let mut queues = Vec::new();
    for ((library, prefix), names) in families {
        let names: Vec<Vec<u8>> = names.into_iter().collect();
        let read = match library {
            Library::Sidekiq => sidekiq::overview(port, &prefix, names.clone()).await,
            Library::Rq => rq::overview(port, &prefix, names.clone()).await,
            Library::Celery => celery::overview(port, &prefix, names.clone(), results).await,
            Library::BullMq | Library::Bull => continue,
        };
        match read {
            Ok(some) => queues.extend(some),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            Err(e) => {
                let error = message(e);
                queues.extend(names.into_iter().map(|name| {
                    let mut queue = Queue::new(
                        QueueRef {
                            library,
                            layout: Layout::Unknown,
                            prefix: prefix.clone(),
                            name,
                        },
                        None,
                    );
                    queue.error = Some(error.clone());
                    queue
                }));
            }
        }
    }
    Ok(queues)
}

fn message(error: ReadError) -> String {
    match error {
        ReadError::Failed(message) | ReadError::NotARead(message) => message,
        ReadError::EndedEarly | ReadError::Cancelled => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use sqlly_core::CellValue;

    use super::super::State;
    use super::super::port::fake::{FakePort, keys, list, one, s};
    use super::*;

    fn kind(port: FakePort, key: &str, kind: &str) -> FakePort {
        port.on(&format!("TYPE {key}"), one(s(kind)))
    }

    #[test]
    fn versions_decide_the_layout() {
        let kinds: Vec<String> = [
            "hash", "string", "list", "none", "none", "zset", "none", "none", "stream",
        ]
        .map(String::from)
        .into();
        let layout = |v| classify(&kinds, v, false).map(|(_, layout)| layout);
        assert_eq!(layout(Some("bullmq:5.12.0")), Some(Layout::BullMq5));
        assert_eq!(layout(Some("bullmq:6.0.0")), Some(Layout::BullMq6));
        assert_eq!(layout(Some("bullmq:51.0.0")), Some(Layout::Unknown));
        assert_eq!(layout(Some("bullmq-pro:7.1.0")), Some(Layout::Unknown));
        assert_eq!(layout(Some("3")), None);
        assert_eq!(layout(None), Some(Layout::BullMqOld));
        let mut bull = kinds.clone();
        bull[0] = "none".into();
        assert_eq!(
            classify(&bull, None, false),
            None,
            "Bull has no events stream"
        );
        bull[8] = "none".into();
        assert_eq!(
            classify(&bull, None, false),
            Some((Library::Bull, Layout::Bull))
        );
        bull[5] = "set".into();
        assert_eq!(
            classify(&bull, None, false),
            Some((Library::Bull, Layout::Unknown))
        );
        assert_eq!(classify(&["none"; 9].map(String::from), None, false), None);
    }

    #[tokio::test]
    async fn each_library_is_found_from_a_short_walk() {
        let port = FakePort::default()
            .on(
                "SQLLY.KEYS * 10000",
                keys(
                    &[
                        ("bull:mail:meta", "hash"),
                        ("user:1:id", "string"),
                        ("app:_kombu.binding.default", "set"),
                        ("vec", "vectorset"),
                        ("celery-task-meta-1", "string"),
                    ],
                    "77",
                ),
            )
            .on(
                "HMGET bull:mail:meta version opts.maxLenEvents",
                list(vec![s("bullmq:6.9.3"), s("10000")]),
            )
            .on("LLEN bull:mail:wait", one(CellValue::I64(3)))
            .on("SMEMBERS rq:queues", list(vec![s("rq:queue:low")]))
            .on("SMEMBERS queues", list(vec![s("critical")]))
            .on(
                "SMEMBERS app:_kombu.binding.default",
                list(vec![s("k\u{6}\u{16}\u{6}\u{16}tasks")]),
            );
        let port = kind(port, "bull:mail:meta", "hash");
        let port = kind(port, "rq:queues", "set");
        let port = kind(port, "queues", "set");
        let port = kind(port, "stat:processed", "string");
        let port = kind(port, "app:_kombu.binding.default", "set");
        let found = discover(&port, None).await.unwrap();
        let names: Vec<_> = found
            .queues
            .iter()
            .map(|q| (q.at.library, q.at.title()))
            .collect();
        assert_eq!(
            names,
            vec![
                (Library::BullMq, "mail".into()),
                (Library::Celery, String::new()),
                (Library::Celery, "tasks".into()),
                (Library::Sidekiq, String::new()),
                (Library::Sidekiq, "critical".into()),
                (Library::Rq, "low".into()),
            ]
        );
        assert_eq!(found.queues[0].count(State::Waiting), Some(3));
        assert_eq!(found.cursor.as_deref(), Some("77"), "the walk is not over");
        assert_eq!(found.vector_sets, vec![b"vec".to_vec()]);
        assert_eq!(found.results.len(), 1);

        let found = discover(&port, Some(found)).await.unwrap();
        assert_eq!((found.cursor.clone(), found.queues.len()), (None, 6));
        assert!(
            !port
                .sent
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("KEYS"))
        );
    }

    #[tokio::test]
    async fn a_set_named_queues_is_not_sidekiq_by_itself() {
        let port = kind(FakePort::default(), "queues", "set")
            .on("SMEMBERS queues", list(vec![s("lunch")]));
        assert_eq!(discover(&port, None).await.unwrap().queues, Vec::new());
    }

    #[tokio::test]
    async fn resque_is_not_taken_for_sidekiq() {
        let job = r#"{"class":"Mail","args":["ann"]}"#;
        let walk = keys(&[("resque:queues", "set")], "0");
        let port = FakePort::default()
            .on("SQLLY.KEYS * 10000", walk)
            .on("SMEMBERS resque:queues", list(vec![s("low")]))
            .on("LINDEX resque:queue:low -1", one(s(job)))
            .on("LINDEX queue:low -1", one(s(job)));
        let port = kind(port, "resque:queues", "set");
        let port = kind(port, "resque:stat:processed", "string");
        let idle = discover(&port, None).await.unwrap();
        assert_eq!(idle.queues, Vec::new(), "an idle Resque");
        let port = kind(port, "resque:queue:low", "list");
        let port = kind(port, "queue:low", "list");
        assert_eq!(discover(&port, None).await.unwrap().queues, Vec::new());
        assert_eq!(find(&port, "low").await.unwrap(), Vec::new());
        let port = port.on(
            "LINDEX queue:low -1",
            one(s(r#"{"class":"Mail","args":[],"jid":"a"}"#)),
        );
        let named = find(&port, "low").await.unwrap();
        assert!(
            named.iter().all(|q| q.at.library == Library::Sidekiq) && named.len() == 2,
            "{named:?}"
        );
    }

    #[tokio::test]
    async fn a_huge_set_of_that_name_is_not_read() {
        let port = kind(FakePort::default(), "queues", "set")
            .on("SCARD queues", one(CellValue::I64(5_000_000)));
        let found = discover(&port, None).await.unwrap();
        assert_eq!((found.queues.len(), found.skipped), (0, 1));
        let sent = port.sent.lock().unwrap();
        assert!(!sent.iter().any(|c| c.starts_with("SMEMBERS queues")));
    }

    #[tokio::test]
    async fn an_unknown_version_is_listed_and_not_counted() {
        let port = kind(FakePort::default(), "bull:mail:meta", "hash").on(
            "HMGET bull:mail:meta version opts.maxLenEvents",
            list(vec![s("bullmq:7.0.0"), CellValue::Null]),
        );
        let queues = find(&port, "mail").await.unwrap();
        assert_eq!(queues.len(), 1);
        assert_eq!(queues[0].at.layout, Layout::Unknown);
        assert_eq!(queues[0].version.as_deref(), Some("bullmq:7.0.0"));
        assert!(
            !port
                .sent
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("LLEN"))
        );
    }
}
