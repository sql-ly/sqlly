//! Job run history that outlives Fabric's own window.
//!
//! Fabric lists about the last 100 finished runs per item ("Most items have
//! a limit of 100 recently completed entities", List Item Job Instances on
//! Microsoft Learn). SQLLY keeps every run it was shown, per account, so
//! older runs stay readable after Fabric drops them. A load only adds and
//! updates runs; a run Fabric stops listing is kept and marked as coming
//! from local history, never deleted because it vanished from a listing.
//!
//! Also here: the sweep that loads many items with a bounded number of
//! requests in flight, retrying throttled (429) replies after their
//! Retry-After.

use std::collections::BTreeMap;
use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::jobs::{JobInstance, JobStatus};
use crate::model::{ListingFailure, ResourceKey};
use crate::rest::{ApiError, Sleeper};

/// Runs older than this many days are dropped from local history.
pub const KEEP_DAYS: i64 = 180;
/// At most this many runs are kept per item (the newest); an item that runs
/// every few minutes would otherwise grow the file without bound.
pub const KEEP_PER_ITEM: usize = 2000;
/// A throttled request is retried this many times, each after Fabric's
/// Retry-After, before the sweep stops starting new requests.
pub const THROTTLE_RETRIES: usize = 3;

/// One run as kept on this computer. Holds what Fabric returned plus when
/// SQLLY first and last saw it; never a token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRun {
    pub id: String,
    pub item: ResourceKey,
    /// Item and workspace names when the run was last seen, so a run of an
    /// item that is gone (or not loaded) still reads by name.
    #[serde(default)]
    pub item_name: Option<String>,
    #[serde(default)]
    pub workspace_name: Option<String>,
    pub job_type: String,
    pub invoke_type: String,
    /// Fabric's status word, verbatim (`Completed`, `InProgress`, …).
    pub status: String,
    #[serde(default)]
    pub failure_code: Option<String>,
    #[serde(default)]
    pub failure_message: Option<String>,
    #[serde(default)]
    pub root_activity_id: Option<String>,
    #[serde(default)]
    pub start: Option<DateTime<Utc>>,
    #[serde(default)]
    pub end: Option<DateTime<Utc>>,
    pub first_seen: DateTime<Utc>,
    /// Last load in which Fabric returned this run.
    pub last_seen: DateTime<Utc>,
}

impl StoredRun {
    pub fn to_instance(&self) -> JobInstance {
        JobInstance {
            id: self.id.clone(),
            item: self.item.clone(),
            job_type: self.job_type.clone(),
            invoke_type: self.invoke_type.clone(),
            status: JobStatus::from_api(&self.status),
            failure_code: self.failure_code.clone(),
            failure_message: self.failure_message.clone(),
            root_activity_id: self.root_activity_id.clone(),
            start: self.start,
            end: self.end,
        }
    }

    /// When the run happened, for retention: its start, else its end, else
    /// when SQLLY first saw it.
    pub fn when(&self) -> DateTime<Utc> {
        self.start.or(self.end).unwrap_or(self.first_seen)
    }
}

/// Fabric's own word for a status, so a stored run reads back as it came.
pub fn status_api_word(status: &JobStatus) -> String {
    match status {
        JobStatus::NotStarted => "NotStarted".into(),
        JobStatus::InProgress => "InProgress".into(),
        JobStatus::Completed => "Completed".into(),
        JobStatus::Failed => "Failed".into(),
        JobStatus::Cancelled => "Cancelled".into(),
        JobStatus::Deduped => "Deduped".into(),
        JobStatus::Unknown(raw) => raw.clone(),
    }
}

/// Where a run in the merged history came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOrigin {
    /// Fabric returned it in the latest complete load of its item.
    Fabric,
    /// Kept on this computer: Fabric did not return it in the latest
    /// complete load of its item (or the item was never loaded fully).
    LocalHistory,
}

/// An account's run history.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHistory {
    /// When this computer started keeping runs for the account.
    #[serde(default)]
    pub since: Option<DateTime<Utc>>,
    #[serde(default)]
    pub runs: Vec<StoredRun>,
    /// Per item, the time of its latest load that listed every page.
    #[serde(default, with = "loaded_map")]
    pub item_loaded: BTreeMap<ResourceKey, DateTime<Utc>>,
}

/// JSON object keys must be strings, so the per-item map is stored as a
/// list of pairs.
mod loaded_map {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<ResourceKey, DateTime<Utc>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let pairs: Vec<(&ResourceKey, &DateTime<Utc>)> = map.iter().collect();
        pairs.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<ResourceKey, DateTime<Utc>>, D::Error> {
        let pairs: Vec<(ResourceKey, DateTime<Utc>)> = Vec::deserialize(d)?;
        Ok(pairs.into_iter().collect())
    }
}

/// What one merge changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MergeSummary {
    pub added: usize,
    pub updated: usize,
}

impl RunHistory {
    /// Adds or refreshes the runs Fabric returned at `now`, matched by item
    /// and job instance ID. A stored run that was queued or running is
    /// replaced by what Fabric says now. `complete_items` are the items
    /// whose listing finished every page; only for them can a run's absence
    /// mean Fabric no longer lists it. Nothing is ever removed here.
    pub fn merge(
        &mut self,
        fetched: &[JobInstance],
        complete_items: &[ResourceKey],
        names: impl Fn(&ResourceKey) -> (Option<String>, Option<String>),
        now: DateTime<Utc>,
    ) -> MergeSummary {
        self.since.get_or_insert(now);
        let mut index: BTreeMap<(ResourceKey, String), usize> = self
            .runs
            .iter()
            .enumerate()
            .map(|(i, r)| ((r.item.clone(), r.id.clone()), i))
            .collect();
        let mut summary = MergeSummary::default();
        for run in fetched {
            let (item_name, workspace_name) = names(&run.item);
            let fresh = StoredRun {
                id: run.id.clone(),
                item: run.item.clone(),
                item_name,
                workspace_name,
                job_type: run.job_type.clone(),
                invoke_type: run.invoke_type.clone(),
                status: status_api_word(&run.status),
                failure_code: run.failure_code.clone(),
                failure_message: run.failure_message.clone(),
                root_activity_id: run.root_activity_id.clone(),
                start: run.start,
                end: run.end,
                first_seen: now,
                last_seen: now,
            };
            match index.get(&(run.item.clone(), run.id.clone())) {
                Some(&i) => {
                    let old = &self.runs[i];
                    let first_seen = old.first_seen.min(now);
                    let item_name = fresh.item_name.clone().or(old.item_name.clone());
                    let workspace_name =
                        fresh.workspace_name.clone().or(old.workspace_name.clone());
                    let updated = StoredRun {
                        first_seen,
                        item_name,
                        workspace_name,
                        ..fresh
                    };
                    if !same_facts(old, &updated) {
                        summary.updated += 1;
                    }
                    self.runs[i] = updated;
                }
                None => {
                    index.insert((run.item.clone(), run.id.clone()), self.runs.len());
                    self.runs.push(fresh);
                    summary.added += 1;
                }
            }
        }
        for key in complete_items {
            self.item_loaded.insert(key.clone(), now);
        }
        summary
    }

    /// Drops runs older than `keep_days` and all but the newest
    /// `keep_per_item` runs of each item. `since` moves up to the cutoff so
    /// "kept since" never names a day whose runs were dropped.
    pub fn prune(&mut self, now: DateTime<Utc>, keep_days: i64, keep_per_item: usize) {
        let cutoff = now - Duration::days(keep_days);
        self.runs.retain(|r| r.when() >= cutoff);
        let mut by_item: BTreeMap<ResourceKey, Vec<StoredRun>> = BTreeMap::new();
        for run in self.runs.drain(..) {
            by_item.entry(run.item.clone()).or_default().push(run);
        }
        for list in by_item.values_mut() {
            list.sort_by(|a, b| b.when().cmp(&a.when()).then_with(|| a.id.cmp(&b.id)));
            list.truncate(keep_per_item);
        }
        self.runs = by_item.into_values().flatten().collect();
        self.runs
            .sort_by(|a, b| b.when().cmp(&a.when()).then_with(|| a.id.cmp(&b.id)));
        if let Some(since) = self.since.as_mut()
            && *since < cutoff
        {
            *since = cutoff;
        }
        self.item_loaded.retain(|_, at| *at >= cutoff);
    }

    pub fn origin(&self, run: &StoredRun) -> RunOrigin {
        match self.item_loaded.get(&run.item) {
            Some(loaded) if run.last_seen >= *loaded => RunOrigin::Fabric,
            _ => RunOrigin::LocalHistory,
        }
    }

    pub fn find(&self, item: &ResourceKey, id: &str) -> Option<&StoredRun> {
        self.runs.iter().find(|r| &r.item == item && r.id == id)
    }

    /// Every kept run as a job instance. A run kept only locally whose last
    /// known status was queued or running is cut off at the time Fabric
    /// last returned it, so it never reads as still going.
    pub fn instances(&self) -> Vec<JobInstance> {
        self.runs
            .iter()
            .map(|r| {
                let mut run = r.to_instance();
                if !run.status.is_terminal()
                    && run.end.is_none()
                    && self.origin(r) == RunOrigin::LocalHistory
                {
                    run.end = Some(r.last_seen.max(run.start.unwrap_or(r.last_seen)));
                }
                run
            })
            .collect()
    }

    /// Kept runs Fabric did not return in the latest complete load of their
    /// item.
    pub fn local_only_count(&self) -> usize {
        self.runs
            .iter()
            .filter(|r| self.origin(r) == RunOrigin::LocalHistory)
            .count()
    }

    pub fn oldest(&self) -> Option<DateTime<Utc>> {
        self.runs.iter().map(StoredRun::when).min()
    }
}

fn same_facts(a: &StoredRun, b: &StoredRun) -> bool {
    a.status == b.status
        && a.start == b.start
        && a.end == b.end
        && a.failure_code == b.failure_code
        && a.failure_message == b.failure_message
        && a.job_type == b.job_type
        && a.invoke_type == b.invoke_type
}

/// Why one item could not be read in a sweep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemFailure {
    pub key: ResourceKey,
    pub kind: ListingFailure,
    /// The service error, verbatim.
    pub message: String,
}

impl ItemFailure {
    pub fn from_error(key: ResourceKey, e: &ApiError) -> Self {
        Self {
            key,
            kind: e.listing_failure(),
            message: e.to_string(),
        }
    }
}

/// How a sweep over one workspace went, so failures show per workspace
/// instead of as silent gaps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceOutcome {
    pub workspace_id: String,
    /// Items SQLLY tried to read in this workspace.
    pub items: usize,
    /// Items read in full.
    pub loaded: usize,
    /// Items read only in part (Fabric had more pages than the budget).
    pub partial: usize,
    pub failed: Vec<ItemFailure>,
    /// Items not read because Fabric throttled the sweep first.
    pub not_started: usize,
    /// The workspace's own item listing failed, so none of its items were
    /// known.
    pub not_listed: bool,
}

impl WorkspaceOutcome {
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty() && self.not_started == 0 && self.partial == 0 && !self.not_listed
    }
}

/// Per-workspace outcomes of a sweep, in `workspaces` order; workspaces in
/// `not_listed` come last.
pub fn outcomes_by_workspace<R>(
    workspaces: &[String],
    done: &[(ResourceKey, Result<R, ApiError>)],
    complete: impl Fn(&R) -> bool,
    not_started: &[ResourceKey],
    not_listed: &[String],
) -> Vec<WorkspaceOutcome> {
    let mut out: Vec<WorkspaceOutcome> = workspaces
        .iter()
        .map(|ws| WorkspaceOutcome {
            workspace_id: ws.clone(),
            items: 0,
            loaded: 0,
            partial: 0,
            failed: Vec::new(),
            not_started: 0,
            not_listed: false,
        })
        .collect();
    let slot = |ws: &str, out: &mut Vec<WorkspaceOutcome>| -> usize {
        match out.iter().position(|o| o.workspace_id == ws) {
            Some(i) => i,
            None => {
                out.push(WorkspaceOutcome {
                    workspace_id: ws.to_string(),
                    items: 0,
                    loaded: 0,
                    partial: 0,
                    failed: Vec::new(),
                    not_started: 0,
                    not_listed: false,
                });
                out.len() - 1
            }
        }
    };
    for (key, result) in done {
        let i = slot(&key.workspace_id, &mut out);
        out[i].items += 1;
        match result {
            Ok(r) if complete(r) => out[i].loaded += 1,
            Ok(_) => out[i].partial += 1,
            Err(e) => out[i].failed.push(ItemFailure::from_error(key.clone(), e)),
        }
    }
    for key in not_started {
        let i = slot(&key.workspace_id, &mut out);
        out[i].items += 1;
        out[i].not_started += 1;
    }
    for ws in not_listed {
        let i = slot(ws, &mut out);
        out[i].not_listed = true;
    }
    out
}

/// What a sweep read, in completion order, and the keys it never started
/// because Fabric kept throttling.
pub struct SweepOutcome<K, R> {
    pub done: Vec<(K, Result<R, ApiError>)>,
    pub not_started: Vec<K>,
}

/// Reads `keys` with up to `concurrency` requests in flight. A throttled
/// reply is retried up to `retries` times after its Retry-After (clamped to
/// `max_wait_secs`; `default_wait_secs` when absent). If a key is still
/// throttled after that, no new key starts; reads already running finish
/// and the rest are returned in `not_started`. `on_each(done, total)` runs
/// as each key finishes.
pub async fn sweep<K, R, F, Fut, S>(
    keys: &[K],
    concurrency: usize,
    retries: usize,
    sleeper: &S,
    waits: (u64, u64),
    fetch: F,
    mut on_each: impl FnMut(usize, usize),
) -> SweepOutcome<K, R>
where
    K: Clone,
    F: Fn(K) -> Fut,
    Fut: Future<Output = Result<R, ApiError>>,
    S: Sleeper + ?Sized,
{
    use futures::StreamExt as _;
    use futures::stream::FuturesUnordered;

    let (default_wait_secs, max_wait_secs) = waits;
    let attempt = |key: K| {
        let fetch = &fetch;
        async move {
            let mut tries = 0;
            loop {
                match fetch(key.clone()).await {
                    Err(ApiError::Throttled {
                        retry_after_secs, ..
                    }) if tries < retries => {
                        tries += 1;
                        let wait = retry_after_secs
                            .unwrap_or(default_wait_secs)
                            .min(max_wait_secs);
                        sleeper.sleep_secs(wait).await;
                    }
                    other => return (key, other),
                }
            }
        }
    };
    let total = keys.len();
    let mut waiting = keys.iter();
    let mut running = FuturesUnordered::new();
    for key in waiting.by_ref().take(concurrency.max(1)) {
        running.push(attempt(key.clone()));
    }
    let mut throttled = false;
    let mut done = Vec::with_capacity(total);
    while let Some((key, result)) = running.next().await {
        throttled |= matches!(result, Err(ApiError::Throttled { .. }));
        done.push((key, result));
        on_each(done.len(), total);
        if !throttled && let Some(next) = waiting.next() {
            running.push(attempt(next.clone()));
        }
    }
    SweepOutcome {
        done,
        not_started: waiting.cloned().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rest::{FabricClient, HttpReply, Listing};
    use crate::test_support::{FakeSleeper, FakeTransport, reply, reply_h, run as block_on};
    use chrono::TimeZone;

    fn t(day: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, h, 0, 0).unwrap()
    }

    fn key(ws: &str, item: &str) -> ResourceKey {
        ResourceKey {
            workspace_id: ws.into(),
            item_id: item.into(),
        }
    }

    fn run(id: &str, item: &str, status: JobStatus, start: DateTime<Utc>) -> JobInstance {
        JobInstance {
            id: id.into(),
            item: key("ws", item),
            job_type: "Pipeline".into(),
            invoke_type: "Scheduled".into(),
            status,
            failure_code: None,
            failure_message: None,
            root_activity_id: None,
            start: Some(start),
            end: None,
        }
    }

    fn no_names(_: &ResourceKey) -> (Option<String>, Option<String>) {
        (None, None)
    }

    #[test]
    fn merge_adds_by_id_and_updates_runs_that_were_still_going() {
        let mut h = RunHistory::default();
        let first = [
            run("a", "p", JobStatus::InProgress, t(1, 8)),
            run("b", "p", JobStatus::NotStarted, t(1, 9)),
        ];
        let s = h.merge(&first, &[key("ws", "p")], no_names, t(1, 10));
        assert_eq!(
            s,
            MergeSummary {
                added: 2,
                updated: 0
            }
        );
        assert_eq!(h.since, Some(t(1, 10)));

        let mut done = run("a", "p", JobStatus::Completed, t(1, 8));
        done.end = Some(t(1, 9));
        let s = h.merge(
            &[done, run("c", "p", JobStatus::Failed, t(2, 1))],
            &[key("ws", "p")],
            no_names,
            t(2, 2),
        );
        assert_eq!(
            s,
            MergeSummary {
                added: 1,
                updated: 1
            }
        );
        let a = h.find(&key("ws", "p"), "a").unwrap();
        assert_eq!(a.status, "Completed");
        assert_eq!(a.first_seen, t(1, 10), "first seen survives an update");
        assert_eq!(a.last_seen, t(2, 2));
        assert_eq!(h.since, Some(t(1, 10)), "since is set once");
    }

    #[test]
    fn a_run_fabric_stops_listing_is_kept_and_marked_local() {
        let mut h = RunHistory::default();
        h.merge(
            &[
                run("old", "p", JobStatus::Completed, t(1, 8)),
                run("new", "p", JobStatus::Completed, t(1, 9)),
            ],
            &[key("ws", "p")],
            no_names,
            t(1, 10),
        );
        // Next load: Fabric lists only "new".
        h.merge(
            &[run("new", "p", JobStatus::Completed, t(1, 9))],
            &[key("ws", "p")],
            no_names,
            t(3, 10),
        );
        assert_eq!(h.runs.len(), 2, "a load never deletes stored runs");
        let old = h.find(&key("ws", "p"), "old").unwrap();
        let new = h.find(&key("ws", "p"), "new").unwrap();
        assert_eq!(h.origin(old), RunOrigin::LocalHistory);
        assert_eq!(h.origin(new), RunOrigin::Fabric);
        assert_eq!(h.local_only_count(), 1);
    }

    #[test]
    fn a_partial_listing_does_not_mark_missing_runs_local() {
        let mut h = RunHistory::default();
        h.merge(
            &[run("a", "p", JobStatus::Completed, t(1, 8))],
            &[key("ws", "p")],
            no_names,
            t(1, 10),
        );
        // Only part of the pages came back: "a" may just be on a later page.
        h.merge(
            &[run("b", "p", JobStatus::Completed, t(2, 8))],
            &[],
            no_names,
            t(2, 10),
        );
        let a = h.find(&key("ws", "p"), "a").unwrap();
        assert_eq!(h.origin(a), RunOrigin::Fabric);
        // "b" came back in a load newer than the item's last complete one.
        let b = h.find(&key("ws", "p"), "b").unwrap();
        assert_eq!(h.origin(b), RunOrigin::Fabric);
        // An item never loaded in full: its runs read as local history.
        h.merge(
            &[run("c", "q", JobStatus::Completed, t(2, 8))],
            &[],
            no_names,
            t(2, 10),
        );
        let c = h.find(&key("ws", "q"), "c").unwrap();
        assert_eq!(h.origin(c), RunOrigin::LocalHistory);
    }

    #[test]
    fn names_are_kept_when_a_later_load_does_not_know_them() {
        let mut h = RunHistory::default();
        h.merge(
            &[run("a", "p", JobStatus::Completed, t(1, 8))],
            &[],
            |_| (Some("GoldLoad".into()), Some("Sales [Prod]".into())),
            t(1, 10),
        );
        h.merge(
            &[run("a", "p", JobStatus::Completed, t(1, 8))],
            &[],
            no_names,
            t(2, 10),
        );
        let a = h.find(&key("ws", "p"), "a").unwrap();
        assert_eq!(a.item_name.as_deref(), Some("GoldLoad"));
        assert_eq!(a.workspace_name.as_deref(), Some("Sales [Prod]"));
    }

    #[test]
    fn prune_keeps_the_window_and_the_newest_per_item() {
        let now = t(10, 0);
        let mut h = RunHistory {
            since: Some(now - Duration::days(400)),
            ..Default::default()
        };
        let mut runs = Vec::new();
        for i in 0..10 {
            runs.push(run(
                &format!("p{i}"),
                "p",
                JobStatus::Completed,
                now - Duration::hours(i),
            ));
        }
        runs.push(run(
            "ancient",
            "q",
            JobStatus::Completed,
            now - Duration::days(200),
        ));
        runs.push(run(
            "recent",
            "q",
            JobStatus::Completed,
            now - Duration::days(100),
        ));
        h.merge(&runs, &[], no_names, now);
        h.since = Some(now - Duration::days(400));
        h.prune(now, 180, 4);
        let ids: Vec<&str> = h.runs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["p0", "p1", "p2", "p3", "recent"]);
        assert_eq!(h.since, Some(now - Duration::days(180)));
    }

    #[test]
    fn stored_history_round_trips_through_json() {
        let mut h = RunHistory::default();
        h.merge(
            &[run("a", "p", JobStatus::Unknown("Paused".into()), t(1, 8))],
            &[key("ws", "p")],
            no_names,
            t(1, 10),
        );
        let text = serde_json::to_string(&h).unwrap();
        let back: RunHistory = serde_json::from_str(&text).unwrap();
        assert_eq!(back, h);
        assert_eq!(
            back.instances()[0].status,
            JobStatus::Unknown("Paused".into()),
            "an unrecognized status reads back verbatim"
        );
    }

    #[test]
    fn status_words_round_trip() {
        for s in [
            JobStatus::NotStarted,
            JobStatus::InProgress,
            JobStatus::Completed,
            JobStatus::Failed,
            JobStatus::Cancelled,
            JobStatus::Deduped,
            JobStatus::Unknown("Throttled".into()),
        ] {
            assert_eq!(JobStatus::from_api(&status_api_word(&s)), s);
        }
    }

    #[test]
    fn outcomes_group_failures_per_workspace() {
        let denied = ApiError::Forbidden {
            message: "no".into(),
            request_id: None,
        };
        let done: Vec<(ResourceKey, Result<Listing<()>, ApiError>)> = vec![
            (
                key("dev", "a"),
                Ok(Listing {
                    items: vec![],
                    complete: true,
                }),
            ),
            (
                key("prod", "b"),
                Ok(Listing {
                    items: vec![],
                    complete: false,
                }),
            ),
            (key("prod", "c"), Err(denied)),
        ];
        let out = outcomes_by_workspace(
            &["dev".into(), "prod".into()],
            &done,
            |l| l.complete,
            &[key("prod", "d")],
            &["finance".into()],
        );
        assert_eq!(out.len(), 3);
        assert!(out[0].is_clean());
        assert_eq!((out[1].items, out[1].loaded, out[1].partial), (3, 0, 1));
        assert_eq!(out[1].failed[0].kind, ListingFailure::NoAccess);
        assert_eq!(out[1].not_started, 1);
        assert!(out[2].not_listed && !out[2].is_clean());
    }

    // ---- sweep -------------------------------------------------------------

    fn throttled(secs: &str) -> HttpReply {
        reply_h(
            429,
            &[("Retry-After", secs)],
            r#"{"errorCode":"RequestBlocked","message":"slow down"}"#,
        )
    }

    /// A transport answering each item's requests from its own script.
    fn scripted(items: &[(&str, Vec<HttpReply>)]) -> FakeTransport {
        let transport = FakeTransport::default();
        for (item, replies) in items {
            transport.route(&format!("/items/{item}/"), replies.clone());
        }
        transport
    }

    const ONE_RUN: &str = r#"{"value":[{"id":"r1","jobType":"Pipeline","invokeType":"Manual","status":"Completed"}]}"#;

    #[test]
    fn sweep_retries_after_retry_after_and_reads_every_item() {
        let transport = scripted(&[
            ("a", vec![throttled("7"), reply(200, ONE_RUN)]),
            ("b", vec![reply(200, ONE_RUN)]),
            ("c", vec![reply(200, r#"{"value":[]}"#)]),
        ]);
        let naps = FakeSleeper::default();
        let client = FabricClient::new(&transport, &naps, "tok");
        let keys = vec![key("ws", "a"), key("ws", "b"), key("ws", "c")];
        let mut progress = Vec::new();
        let out = block_on(sweep(
            &keys,
            2,
            THROTTLE_RETRIES,
            &naps,
            (2, 30),
            |k: ResourceKey| {
                let client = &client;
                async move { client.list_job_instances(&k).await }
            },
            |d, t| progress.push((d, t)),
        ));
        assert_eq!(out.done.len(), 3);
        assert!(out.not_started.is_empty());
        assert!(out.done.iter().all(|(_, r)| r.is_ok()));
        assert_eq!(*naps.slept.borrow(), vec![7]);
        assert_eq!(progress.last(), Some(&(3, 3)));
    }

    #[test]
    fn sweep_stops_starting_new_reads_when_throttling_persists() {
        let transport = scripted(&[
            ("a", vec![throttled("120")]),
            ("b", vec![reply(200, ONE_RUN)]),
            ("c", vec![reply(200, ONE_RUN)]),
        ]);
        let naps = FakeSleeper::default();
        let client = FabricClient::new(&transport, &naps, "tok");
        let keys = vec![key("ws", "a"), key("ws", "b"), key("ws", "c")];
        let out = block_on(sweep(
            &keys,
            1,
            2,
            &naps,
            (2, 30),
            |k: ResourceKey| {
                let client = &client;
                async move { client.list_job_instances(&k).await }
            },
            |_, _| {},
        ));
        assert_eq!(out.done.len(), 1);
        assert!(matches!(out.done[0].1, Err(ApiError::Throttled { .. })));
        assert_eq!(out.not_started, vec![key("ws", "b"), key("ws", "c")]);
        // Retry-After is honoured but clamped to the longest wait given.
        assert_eq!(*naps.slept.borrow(), vec![30, 30]);
    }

    #[test]
    fn sweep_with_the_client_throttle_waits_honours_a_long_retry_after() {
        // Fabric asks for 60 s. Waiting only 30 would be refused again and
        // spend a second retry on a request Fabric said would fail.
        let transport = scripted(&[("a", vec![throttled("60"), reply(200, ONE_RUN)])]);
        let naps = FakeSleeper::default();
        let client = FabricClient::new(&transport, &naps, "tok");
        let out = block_on(sweep(
            &[key("ws", "a")],
            1,
            THROTTLE_RETRIES,
            &naps,
            client.throttle_waits(),
            |k: ResourceKey| {
                let client = &client;
                async move { client.list_job_instances(&k).await }
            },
            |_, _| {},
        ));
        assert!(out.done[0].1.is_ok());
        assert_eq!(*naps.slept.borrow(), vec![60]);
        assert_eq!(transport.urls().len(), 2);
    }
}
