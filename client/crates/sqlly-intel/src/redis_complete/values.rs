//! Names a command's argument takes from the server rather than from the
//! command's grammar: configuration parameters, ACL users and categories,
//! pub/sub channels, stream groups and consumers, search indexes, database
//! numbers and cluster nodes, plus the keys that share the typed prefix.
//!
//! The catalog never talks to a server itself. When a slot needs a set it
//! does not hold, it queues a [`ValueRequest`]; the editor hands the queue
//! to the app, which runs the lookup and calls back into the catalog.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::query::safety::redis::quote_argument;

use super::acl::AclRules;
use super::keys::KnownKey;

/// How long a server-wide list is offered before the next request queues
/// a refresh (the stale list is still offered meanwhile).
const FRESH_FOR: Duration = Duration::from_secs(30);
/// A per-key list (a stream's groups) goes stale sooner: the command the
/// user is typing may have just created one.
const SCOPED_FRESH_FOR: Duration = Duration::from_secs(5);

/// The shortest prefix that triggers a key scan; a one-character prefix
/// matches too much to be worth a round trip.
pub const MIN_KEY_PREFIX: usize = 2;

/// Queued lookups nobody collects are dropped past this many.
pub const MAX_QUEUED: usize = 64;

/// Lookups in flight at once; past this, new ones wait for a later
/// keystroke rather than piling up.
pub const MAX_PENDING: usize = MAX_QUEUED * 2;

/// A lookup that failed (an ACL refusal, a server error) is not asked
/// again for this long; the refresh button clears it sooner.
pub const RETRY_FAILED_AFTER: Duration = Duration::from_secs(60);

/// A server-provided list of names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueSet {
    ConfigParameter,
    AclUser,
    AclCategory,
    Channel,
    SearchIndex,
    Database,
    ClusterNode,
    /// A stream's consumer groups, scoped to the typed key.
    StreamGroup,
    /// A group's consumers, scoped to the typed key and group.
    StreamConsumer,
}

impl ValueSet {
    /// What the completion popup calls the list.
    pub fn detail(&self) -> &'static str {
        match self {
            ValueSet::ConfigParameter => "configuration parameter",
            ValueSet::AclUser => "ACL user",
            ValueSet::AclCategory => "ACL category",
            ValueSet::Channel => "channel",
            ValueSet::SearchIndex => "search index",
            ValueSet::Database => "database",
            ValueSet::ClusterNode => "cluster node",
            ValueSet::StreamGroup => "consumer group",
            ValueSet::StreamConsumer => "consumer",
        }
    }

    fn scoped(&self) -> bool {
        matches!(self, ValueSet::StreamGroup | ValueSet::StreamConsumer)
    }
}

/// A lookup the app should run: the catalog holds nothing fresh for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ValueRequest {
    /// Refresh a server-wide list that has gone stale.
    Global(ValueSet),
    /// Keys in `database` whose name starts with `prefix`.
    Keys { database: String, prefix: String },
    /// The consumer groups of a stream.
    StreamGroups { database: String, key: String },
    /// The consumers of one of a stream's groups.
    StreamConsumers {
        database: String,
        key: String,
        group: String,
    },
    /// What is inside a key (its fields, members, entry IDs or JSON paths),
    /// a key's hover details, or the server's functions (see
    /// [`super::contents`]).
    Detail(super::contents::DetailRequest),
}

impl ValueRequest {
    /// What a failure of this lookup says no to: a refused key scan
    /// refuses every prefix of that database, so the next keystroke's
    /// prefix is not sent either. Other lookups fail on their own.
    pub fn failure_scope(&self) -> ValueRequest {
        match self {
            ValueRequest::Keys { database, .. } => ValueRequest::Keys {
                database: database.clone(),
                prefix: String::new(),
            },
            other => other.clone(),
        }
    }
}

/// The newest generation of the catalog's contents, so an editor can tell
/// a push that changed something from one that did not.
static GENERATION: AtomicUsize = AtomicUsize::new(0);

fn bump_generation() {
    GENERATION.fetch_add(1, Ordering::Release);
}

/// The catalog's contents as of the last reply.
pub fn generation() -> usize {
    GENERATION.load(Ordering::Acquire)
}

struct Loaded<T> {
    at: Instant,
    values: Arc<Vec<T>>,
}

#[derive(Default)]
struct Inner {
    global: HashMap<ValueSet, Loaded<String>>,
    /// Scoped lists keyed by `(database, key[, group])`.
    scoped: HashMap<(String, String, Option<String>), Loaded<String>>,
    keys: HashMap<(String, String), Loaded<KnownKey>>,
    /// Lists the server refused (an ACL rule); never asked for again.
    denied: HashSet<ValueSet>,
    /// The ACL rules of the connected user, when the server told them.
    acl_rules: Option<Arc<AclRules>>,
    /// Key contents, key hover details and function names.
    details: super::contents::DetailStore,
}

/// The server-provided names offered in argument slots, one per
/// connection. Cheap to clone behind an `Arc` and shared by every editor
/// tab on the connection.
pub struct ValueCatalog {
    inner: RwLock<Inner>,
    /// Requests the app is running (or that wait in the queue).
    pending: Mutex<HashSet<ValueRequest>>,
    /// Requests waiting for the editor to hand them to the app.
    queued: Mutex<Vec<ValueRequest>>,
    /// Lookups that failed, by [`ValueRequest::failure_scope`], with when.
    failed: Mutex<HashMap<ValueRequest, Instant>>,
}

impl Default for ValueCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ValueCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValueCatalog").finish_non_exhaustive()
    }
}

impl ValueCatalog {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(Inner::default()),
            pending: Mutex::new(HashSet::new()),
            queued: Mutex::new(Vec::new()),
            failed: Mutex::new(HashMap::new()),
        }
    }

    /// Replace a server-wide list.
    pub fn replace(&self, set: ValueSet, values: Vec<String>) {
        self.replace_at(set, values, Instant::now());
    }

    fn replace_at(&self, set: ValueSet, values: Vec<String>, at: Instant) {
        if let Ok(mut inner) = self.inner.write() {
            inner.denied.remove(&set);
            inner.global.insert(
                set,
                Loaded {
                    at,
                    values: Arc::new(values),
                },
            );
        }
        bump_generation();
    }

    /// True once `set` has been loaded or refused on this connection, so
    /// the connect-time load can skip it.
    pub fn has_global(&self, set: ValueSet) -> bool {
        self.inner
            .read()
            .is_ok_and(|inner| inner.global.contains_key(&set) || inner.denied.contains(&set))
    }

    /// The rules `ACL LIST` prints for the connected user; completion sets
    /// aside the commands they refuse.
    pub fn set_acl_rules(&self, rules: AclRules) {
        if let Ok(mut inner) = self.inner.write() {
            inner.acl_rules = Some(Arc::new(rules));
        }
        bump_generation();
    }

    /// The connected user's ACL rules, when known.
    pub fn acl_rules(&self) -> Option<Arc<AclRules>> {
        self.inner
            .read()
            .ok()
            .and_then(|inner| inner.acl_rules.clone())
    }

    /// Forget the ACL rules (the server did not answer).
    pub fn clear_acl_rules(&self) {
        if let Ok(mut inner) = self.inner.write() {
            inner.acl_rules = None;
        }
        bump_generation();
    }

    /// Remember that the server refused a list, so it is not asked for
    /// again on this connection.
    pub fn mark_denied(&self, set: ValueSet) {
        if let Ok(mut inner) = self.inner.write() {
            inner.denied.insert(set);
            inner.global.remove(&set);
        }
    }

    /// The consumer groups of `key` (group `None`) or the consumers of
    /// `group` in `key`.
    pub fn set_scoped(&self, database: &str, key: &str, group: Option<&str>, values: Vec<String>) {
        if let Ok(mut inner) = self.inner.write() {
            inner.scoped.insert(
                (
                    database.to_string(),
                    key.to_string(),
                    group.map(str::to_string),
                ),
                Loaded {
                    at: Instant::now(),
                    values: Arc::new(values),
                },
            );
        }
        bump_generation();
    }

    /// Keys in `database` whose name starts with `prefix`.
    pub fn set_keys(&self, database: &str, prefix: &str, keys: Vec<KnownKey>) {
        if let Ok(mut inner) = self.inner.write() {
            inner.keys.insert(
                (database.to_string(), prefix.to_string()),
                Loaded {
                    at: Instant::now(),
                    values: Arc::new(keys),
                },
            );
        }
        bump_generation();
    }

    /// Forget the key lists of `database` (a write tab may have changed
    /// the keys that match them).
    pub fn invalidate_keys(&self, database: &str) {
        if let Ok(mut inner) = self.inner.write() {
            inner.keys.retain(|(db, _), _| db != database);
        }
    }

    /// Drop a key from every cached key list (the user just deleted it).
    pub fn forget_key(&self, database: &str, key: &str) {
        let mut changed = false;
        if let Ok(mut inner) = self.inner.write() {
            for ((db, _), loaded) in inner.keys.iter_mut() {
                if db == database
                    && let Some(index) = loaded.values.iter().position(|k| k.name == key)
                {
                    Arc::make_mut(&mut loaded.values).remove(index);
                    changed = true;
                }
            }
        }
        if changed {
            bump_generation();
        }
    }

    /// Up to `limit` names of `set` starting with `prefix`, ignoring case.
    /// `None` when the list is not loaded (or was refused); in that case a
    /// request is queued when the catalog can fetch.
    pub fn matching(
        &self,
        set: ValueSet,
        database: &str,
        scope: Option<(&str, Option<&str>)>,
        prefix: &str,
        limit: usize,
    ) -> Option<Arc<Vec<String>>> {
        let (fresh, values) = {
            let Ok(inner) = self.inner.read() else {
                return None;
            };
            if set.scoped() {
                let (key, group) = scope?;
                let Some(loaded) = inner.scoped.get(&(
                    database.to_string(),
                    key.to_string(),
                    group.map(str::to_string),
                )) else {
                    drop(inner);
                    self.ask_for_scoped(set, database, scope);
                    return None;
                };
                (
                    loaded.at.elapsed() <= SCOPED_FRESH_FOR,
                    loaded.values.clone(),
                )
            } else {
                if inner.denied.contains(&set) {
                    return None;
                }
                let loaded = inner.global.get(&set)?;
                (loaded.at.elapsed() <= FRESH_FOR, loaded.values.clone())
            }
        };
        if !fresh {
            if set.scoped() {
                self.ask_for_scoped(set, database, scope);
            } else {
                // The stale list is still offered; the refresh lands on a
                // later keystroke.
                self.need(ValueRequest::Global(set));
            }
        }
        let mut found: Vec<String> = values
            .iter()
            .filter(|v| starts_with_ci(v, prefix))
            .cloned()
            .collect();
        if found.len() > limit {
            found.truncate(limit);
        }
        Some(Arc::new(found))
    }

    /// The keys a prefix scan found, when one answered recently. `None`
    /// queues the scan.
    pub fn keys_for(&self, database: &str, prefix: &str) -> Option<Arc<Vec<KnownKey>>> {
        let (fresh, values) = {
            let Ok(inner) = self.inner.read() else {
                return None;
            };
            let Some(loaded) = inner.keys.get(&(database.to_string(), prefix.to_string())) else {
                drop(inner);
                self.need(ValueRequest::Keys {
                    database: database.to_string(),
                    prefix: prefix.to_string(),
                });
                return None;
            };
            (
                loaded.at.elapsed() <= SCOPED_FRESH_FOR,
                loaded.values.clone(),
            )
        };
        if !fresh {
            self.need(ValueRequest::Keys {
                database: database.to_string(),
                prefix: prefix.to_string(),
            });
        }
        Some(values)
    }

    /// Queue a lookup unless the same one is already running or queued,
    /// or failed less than [`RETRY_FAILED_AFTER`] ago. No app reads the
    /// queue (the CLI, a test): nothing leaves it, and it never grows past
    /// [`MAX_QUEUED`]. A request the full queue turns away is not marked
    /// pending, so a later keystroke asks for it again.
    pub fn need(&self, request: ValueRequest) {
        self.need_at(request, Instant::now());
    }

    fn need_at(&self, request: ValueRequest, now: Instant) {
        if self.recently_failed(&request, now) {
            return;
        }
        let (Ok(mut pending), Ok(mut queued)) = (self.pending.lock(), self.queued.lock()) else {
            return;
        };
        if pending.contains(&request) || queued.len() >= MAX_QUEUED || pending.len() >= MAX_PENDING
        {
            return;
        }
        pending.insert(request.clone());
        queued.push(request);
    }

    fn recently_failed(&self, request: &ValueRequest, now: Instant) -> bool {
        let Ok(mut failed) = self.failed.lock() else {
            return false;
        };
        let scope = request.failure_scope();
        match failed.get(&scope) {
            Some(at) if now.saturating_duration_since(*at) < RETRY_FAILED_AFTER => true,
            Some(_) => {
                failed.remove(&scope);
                false
            }
            None => false,
        }
    }

    /// The app's lookup failed (refused or errored): it is finished, and
    /// it (or, for a key scan, any scan of that database) is not asked
    /// again for [`RETRY_FAILED_AFTER`].
    pub fn request_failed(&self, request: &ValueRequest) {
        self.request_failed_at(request, Instant::now());
    }

    fn request_failed_at(&self, request: &ValueRequest, now: Instant) {
        if let Ok(mut failed) = self.failed.lock() {
            failed.insert(request.failure_scope(), now);
        }
        self.request_finished(request);
    }

    /// Drop every lookup still waiting or running (the connection closed):
    /// their answers will not come, and the next connect asks again.
    pub fn cancel_pending(&self) {
        if let Ok(mut queued) = self.queued.lock() {
            queued.clear();
        }
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
    }

    /// The oldest queued lookup, for the app to run.
    pub fn take_queued(&self) -> Option<ValueRequest> {
        let mut queued = self.queued.lock().ok()?;
        if queued.is_empty() {
            None
        } else {
            Some(queued.remove(0))
        }
    }

    /// True while the app runs this request (or it waits in the queue).
    pub fn is_pending(&self, request: &ValueRequest) -> bool {
        self.pending
            .lock()
            .map(|pending| pending.contains(request))
            .unwrap_or(false)
    }

    /// The app finished a request (it answered or was refused).
    pub fn request_finished(&self, request: &ValueRequest) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(request);
        }
    }

    /// Forget every cached name and failed lookup (a refresh asked the
    /// server again).
    pub fn clear(&self) {
        if let Ok(mut inner) = self.inner.write() {
            *inner = Inner::default();
        }
        if let Ok(mut failed) = self.failed.lock() {
            failed.clear();
        }
        bump_generation();
    }

    fn ask_for_scoped(&self, set: ValueSet, database: &str, scope: Option<(&str, Option<&str>)>) {
        let Some((key, group)) = scope else {
            return;
        };
        match set {
            ValueSet::StreamGroup => self.need(ValueRequest::StreamGroups {
                database: database.to_string(),
                key: key.to_string(),
            }),
            ValueSet::StreamConsumer => {
                let Some(group) = group else {
                    return;
                };
                self.need(ValueRequest::StreamConsumers {
                    database: database.to_string(),
                    key: key.to_string(),
                    group: group.to_string(),
                });
            }
            _ => {}
        }
    }
}

impl ValueCatalog {
    /// Read the key-detail store (see [`super::contents`]).
    pub(super) fn read_details<R>(
        &self,
        read: impl FnOnce(&super::contents::DetailStore) -> R,
    ) -> Option<R> {
        self.inner.read().ok().map(|inner| read(&inner.details))
    }

    /// Change the key-detail store and tell the editors something moved.
    pub(super) fn write_details<R>(
        &self,
        write: impl FnOnce(&mut super::contents::DetailStore) -> R,
    ) -> Option<R> {
        let out = self
            .inner
            .write()
            .ok()
            .map(|mut inner| write(&mut inner.details));
        bump_generation();
        out
    }
}

fn starts_with_ci(value: &str, prefix: &str) -> bool {
    value.len() >= prefix.len()
        && value
            .as_bytes()
            .iter()
            .zip(prefix.as_bytes())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// Insert text for a server-provided name.
pub fn insert_text(value: &str) -> String {
    quote_argument(value.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unloaded_list_is_not_offered_until_the_app_answers() {
        let catalog = ValueCatalog::default();
        assert!(
            catalog
                .matching(ValueSet::AclUser, "0", None, "", 50)
                .is_none()
        );
        catalog.replace(
            ValueSet::AclUser,
            vec!["default".into(), "app".into(), "App2".into()],
        );
        let found = catalog
            .matching(ValueSet::AclUser, "0", None, "APP", 50)
            .unwrap();
        assert_eq!(&*found, &["app".to_string(), "App2".to_string()]);
        assert!(
            catalog
                .matching(ValueSet::AclUser, "0", None, "zz", 50)
                .unwrap()
                .is_empty()
        );
        // Server-wide lists are loaded at connect time, never queued.
        assert!(catalog.take_queued().is_none());
    }

    #[test]
    fn a_refused_list_is_not_offered_again() {
        let catalog = ValueCatalog::default();
        catalog.mark_denied(ValueSet::Channel);
        assert!(
            catalog
                .matching(ValueSet::Channel, "0", None, "", 50)
                .is_none()
        );
        assert!(catalog.take_queued().is_none());
    }

    #[test]
    fn scoped_lists_queue_a_lookup_and_follow_the_typed_key() {
        let catalog = ValueCatalog::default();
        assert!(
            catalog
                .matching(ValueSet::StreamGroup, "0", Some(("events", None)), "", 50)
                .is_none()
        );
        assert_eq!(
            catalog.take_queued(),
            Some(ValueRequest::StreamGroups {
                database: "0".into(),
                key: "events".into(),
            })
        );
        assert!(
            catalog.take_queued().is_none(),
            "the same lookup is not queued twice while it runs"
        );
        catalog.set_scoped("0", "events", None, vec!["g1".into(), "g2".into()]);
        catalog.request_finished(&ValueRequest::StreamGroups {
            database: "0".into(),
            key: "events".into(),
        });
        let found = catalog
            .matching(ValueSet::StreamGroup, "0", Some(("events", None)), "G", 50)
            .unwrap();
        assert_eq!(&*found, &["g1".to_string(), "g2".to_string()]);
        // The same list is scoped to its own key.
        assert!(
            catalog
                .matching(ValueSet::StreamGroup, "0", Some(("other", None)), "", 50)
                .is_none()
        );
        assert_eq!(
            catalog.take_queued(),
            Some(ValueRequest::StreamGroups {
                database: "0".into(),
                key: "other".into(),
            })
        );
    }

    #[test]
    fn a_consumer_lookup_names_the_typed_group() {
        let catalog = ValueCatalog::default();
        assert!(
            catalog
                .matching(
                    ValueSet::StreamConsumer,
                    "0",
                    Some(("events", Some("g1"))),
                    "",
                    50
                )
                .is_none()
        );
        assert_eq!(
            catalog.take_queued(),
            Some(ValueRequest::StreamConsumers {
                database: "0".into(),
                key: "events".into(),
                group: "g1".into(),
            })
        );
    }

    #[test]
    fn key_lists_are_per_database_and_prefix() {
        let catalog = ValueCatalog::default();
        let key = |name: &str| KnownKey {
            name: name.into(),
            kind: "hash".into(),
        };
        catalog.set_keys("1", "us", vec![key("user:1"), key("user:2")]);
        assert_eq!(catalog.keys_for("1", "us").unwrap().len(), 2);
        assert!(catalog.keys_for("2", "us").is_none());
        catalog.forget_key("1", "user:1");
        assert_eq!(catalog.keys_for("1", "us").unwrap().len(), 1);
        catalog.invalidate_keys("1");
        assert!(catalog.keys_for("1", "us").is_none());
        assert_eq!(
            catalog.take_queued(),
            Some(ValueRequest::Keys {
                database: "2".into(),
                prefix: "us".into(),
            })
        );
    }

    #[test]
    fn a_queue_nobody_reads_stops_growing() {
        let catalog = ValueCatalog::default();
        for i in 0..(MAX_QUEUED + 10) {
            catalog.need(ValueRequest::Keys {
                database: "0".into(),
                prefix: format!("p{i}"),
            });
        }
        let mut drained = 0;
        while catalog.take_queued().is_some() {
            drained += 1;
        }
        assert_eq!(drained, MAX_QUEUED);
    }

    #[test]
    fn a_request_the_full_queue_turns_away_is_asked_again_later() {
        let catalog = ValueCatalog::default();
        let request = |i: usize| ValueRequest::Keys {
            database: "0".into(),
            prefix: format!("p{i}"),
        };
        for i in 0..=MAX_QUEUED {
            catalog.need(request(i));
        }
        let dropped = request(MAX_QUEUED);
        assert!(
            !catalog.is_pending(&dropped),
            "a request that never reached the queue is not pending"
        );
        assert!(catalog.take_queued().is_some());
        catalog.need(dropped.clone());
        assert!(catalog.is_pending(&dropped));
    }

    #[test]
    fn requests_in_flight_are_bounded() {
        let catalog = ValueCatalog::default();
        let mut taken = 0;
        for i in 0..(MAX_PENDING * 2) {
            catalog.need(ValueRequest::Keys {
                database: "0".into(),
                prefix: format!("p{i}"),
            });
            // The app takes each one and never answers.
            while catalog.take_queued().is_some() {
                taken += 1;
            }
        }
        assert_eq!(taken, MAX_PENDING);
        catalog.cancel_pending();
        catalog.need(ValueRequest::Keys {
            database: "0".into(),
            prefix: "again".into(),
        });
        assert!(
            catalog.take_queued().is_some(),
            "a disconnect frees the slots"
        );
    }

    #[test]
    fn a_failed_lookup_is_not_asked_again_until_it_may_retry() {
        let catalog = ValueCatalog::default();
        let t0 = Instant::now();
        let groups = ValueRequest::StreamGroups {
            database: "0".into(),
            key: "events".into(),
        };
        catalog.need_at(groups.clone(), t0);
        assert_eq!(catalog.take_queued(), Some(groups.clone()));
        catalog.request_failed_at(&groups, t0);
        assert!(!catalog.is_pending(&groups));
        catalog.need_at(groups.clone(), t0 + Duration::from_secs(10));
        assert!(catalog.take_queued().is_none(), "refused a moment ago");
        catalog.need_at(groups.clone(), t0 + RETRY_FAILED_AFTER);
        assert_eq!(catalog.take_queued(), Some(groups.clone()));

        // A refused key scan refuses the next prefix in that database too,
        // not in another database.
        let keys = |db: &str, prefix: &str| ValueRequest::Keys {
            database: db.into(),
            prefix: prefix.into(),
        };
        catalog.request_failed_at(&keys("0", "us"), t0);
        catalog.need_at(keys("0", "use"), t0 + Duration::from_secs(1));
        catalog.need_at(keys("1", "use"), t0 + Duration::from_secs(1));
        assert_eq!(catalog.take_queued(), Some(keys("1", "use")));
        assert!(catalog.take_queued().is_none());

        // The refresh button forgets the failures.
        catalog.clear();
        catalog.need_at(keys("0", "use"), t0 + Duration::from_secs(2));
        assert_eq!(catalog.take_queued(), Some(keys("0", "use")));
    }

    #[test]
    fn a_stale_server_wide_list_is_still_offered_and_refreshed() {
        let catalog = ValueCatalog::default();
        let Some(long_ago) = Instant::now().checked_sub(FRESH_FOR * 2) else {
            return;
        };
        catalog.replace_at(ValueSet::Channel, vec!["news".into()], long_ago);
        assert!(catalog.has_global(ValueSet::Channel));
        let found = catalog
            .matching(ValueSet::Channel, "0", None, "", 10)
            .expect("the stale list is still offered");
        assert_eq!(&*found, &["news".to_string()]);
        assert_eq!(
            catalog.take_queued(),
            Some(ValueRequest::Global(ValueSet::Channel))
        );
        // Only one refresh at a time.
        catalog.matching(ValueSet::Channel, "0", None, "", 10);
        assert!(catalog.take_queued().is_none());
        catalog.replace(ValueSet::Channel, vec!["news".into(), "alerts".into()]);
        catalog.request_finished(&ValueRequest::Global(ValueSet::Channel));
        catalog.matching(ValueSet::Channel, "0", None, "", 10);
        assert!(catalog.take_queued().is_none(), "fresh again");
        // A refused list is never refreshed.
        catalog.mark_denied(ValueSet::AclUser);
        assert!(catalog.has_global(ValueSet::AclUser));
        assert!(
            catalog
                .matching(ValueSet::AclUser, "0", None, "", 10)
                .is_none()
        );
        assert!(catalog.take_queued().is_none());
    }

    #[test]
    fn names_insert_quoted_only_when_needed() {
        assert_eq!(insert_text("maxmemory-policy"), "maxmemory-policy");
        assert_eq!(insert_text("a b\"c"), "\"a b\\\"c\"");
    }
}
