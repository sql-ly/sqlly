//! Keeps what was read for as long as it may be used: a plain secret for a
//! minute, a leased login for as long as its lease is renewed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sqlly_core::StudioResult;
use sqlly_core::external_secret::{ExternalCredentials, ExternalSecret};

/// Spares a burst of connections one read each. Short, so a rotated password
/// is picked up; a refused one is dropped at once.
const CACHE_FOR: Duration = Duration::from_secs(60);
/// A lease that renews to less than this has reached its maximum lifetime.
const SHORTEST_RENEWAL: Duration = Duration::from_secs(5);

/// A HashiCorp Vault lease and what is needed to renew or revoke it.
#[derive(Clone)]
pub(super) struct Lease {
    pub id: String,
    pub address: String,
    pub namespace: Option<String>,
    pub token: String,
    /// The token was made for this lease (AppRole) and ends with it.
    pub owns_token: bool,
    pub renewable: bool,
    pub ttl: Duration,
}

pub(super) struct Fetched {
    pub credentials: ExternalCredentials,
    pub lease: Option<Lease>,
}

#[async_trait::async_trait]
pub(super) trait Provider: Send + Sync {
    async fn fetch(&self, secret: &ExternalSecret) -> StudioResult<Fetched>;
    /// The new time to live.
    async fn renew(&self, lease: &Lease) -> StudioResult<Duration>;
    async fn revoke(&self, lease: &Lease) -> StudioResult<()>;
}

/// Counts the logins a reference has stood for. A connection is reusable only
/// under the count it was opened with.
#[derive(Default)]
struct LeaseClock {
    generation: u64,
    ends: Option<Instant>,
}

impl LeaseClock {
    /// An ended lease already reads as the next one.
    fn read(&self, now: Instant) -> u64 {
        self.generation + u64::from(self.ends.is_some_and(|ends| ends <= now))
    }

    fn live(&self, now: Instant) -> bool {
        self.ends.is_some_and(|ends| ends > now)
    }

    fn started(&mut self, now: Instant, ttl: Duration) {
        if self.ends.is_some() {
            self.generation += 1;
        }
        self.extended(now, ttl);
    }

    /// Ends a little early, so no connection starts on a dying login.
    fn extended(&mut self, now: Instant, ttl: Duration) {
        self.ends = Some(now + ttl.saturating_sub((ttl / 10).min(Duration::from_secs(30))));
    }
}

struct Held {
    credentials: ExternalCredentials,
    read_at: Instant,
    lease_id: Option<String>,
}

#[derive(Default)]
struct State {
    held: Option<Held>,
    clock: LeaseClock,
}

#[derive(Default)]
struct Slot {
    /// Held while reading, so a second connection waits for the first answer.
    reading: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

struct LiveLease {
    lease: Lease,
    secret: ExternalSecret,
    username: Option<String>,
    expires: Instant,
}

/// A login SQLLY holds now, for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseInfo {
    pub secret: ExternalSecret,
    pub username: Option<String>,
    pub remaining: Duration,
    pub renewable: bool,
}

pub(super) struct Broker {
    provider: Box<dyn Provider>,
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    leases: Mutex<Vec<LiveLease>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Broker {
    pub fn new(provider: Box<dyn Provider>) -> Self {
        Self {
            provider,
            slots: Mutex::default(),
            leases: Mutex::default(),
        }
    }

    fn slot(&self, secret: &ExternalSecret) -> Arc<Slot> {
        lock(&self.slots).entry(secret.key()).or_default().clone()
    }

    fn usable(slot: &Slot, now: Instant) -> Option<ExternalCredentials> {
        let state = lock(&slot.state);
        let held = state.held.as_ref()?;
        let good = match held.lease_id {
            Some(_) => state.clock.live(now),
            None => now.saturating_duration_since(held.read_at) < CACHE_FOR,
        };
        good.then(|| held.credentials.clone())
    }

    /// Runs on the module's own runtime: a new lease starts its renewal here.
    pub async fn resolve(
        self: Arc<Self>,
        secret: ExternalSecret,
    ) -> StudioResult<ExternalCredentials> {
        let slot = self.slot(&secret);
        let _reading = slot.reading.lock().await;
        if let Some(credentials) = Self::usable(&slot, Instant::now()) {
            return Ok(credentials);
        }
        // Forget the old answer first: a failed read must leave nothing.
        lock(&slot.state).held = None;
        let fetched = self.provider.fetch(&secret).await?;
        let now = Instant::now();
        {
            let mut state = lock(&slot.state);
            if let Some(lease) = &fetched.lease {
                state.clock.started(now, lease.ttl);
            }
            state.held = Some(Held {
                credentials: fetched.credentials.clone(),
                read_at: now,
                lease_id: fetched.lease.as_ref().map(|lease| lease.id.clone()),
            });
        }
        if let Some(lease) = fetched.lease {
            {
                let mut leases = lock(&self.leases);
                leases.retain(|live| live.expires > now);
                leases.push(LiveLease {
                    lease: lease.clone(),
                    secret: secret.clone(),
                    username: fetched.credentials.username.clone(),
                    expires: now + lease.ttl,
                });
            }
            if lease.renewable {
                tokio::spawn(self.clone().keep(slot.clone(), lease));
            }
        }
        Ok(fetched.credentials)
    }

    /// Renew `lease` after two thirds of its life until it is replaced or
    /// cannot be. A failed renewal is tried again in the time that is left.
    async fn keep(self: Arc<Self>, slot: Arc<Slot>, lease: Lease) {
        let mut left = lease.ttl;
        while left >= SHORTEST_RENEWAL {
            tokio::time::sleep(left * 2 / 3).await;
            left = match self.renew(&slot, &lease).await {
                Some(Ok(ttl)) => ttl,
                Some(Err(())) => left / 3,
                None => return,
            };
        }
    }

    /// `None` once the lease is no longer the one in use.
    async fn renew(&self, slot: &Slot, lease: &Lease) -> Option<Result<Duration, ()>> {
        let current = |state: &State| {
            state
                .held
                .as_ref()
                .is_some_and(|held| held.lease_id.as_deref() == Some(lease.id.as_str()))
        };
        if !current(&lock(&slot.state)) {
            return None;
        }
        match self.provider.renew(lease).await {
            Ok(ttl) => {
                let now = Instant::now();
                let mut state = lock(&slot.state);
                if !current(&state) {
                    return None;
                }
                state.clock.extended(now, ttl);
                drop(state);
                for live in lock(&self.leases).iter_mut() {
                    if live.lease.id == lease.id {
                        live.expires = now + ttl;
                    }
                }
                Some(Ok(ttl))
            }
            Err(error) => {
                tracing::warn!(%error, "a database login lease could not be renewed");
                Some(Err(()))
            }
        }
    }

    /// Drop `credentials` if they are still the ones held.
    pub fn refused(&self, secret: &ExternalSecret, credentials: &ExternalCredentials) {
        let slot = self.slot(secret);
        let mut state = lock(&slot.state);
        if state
            .held
            .as_ref()
            .is_some_and(|held| held.credentials == *credentials)
        {
            state.held = None;
            if state.clock.ends.is_some() {
                state.clock.ends = Some(Instant::now());
            }
        }
    }

    /// Make the next read ask the provider again. A live lease stays.
    pub fn forget_cached(&self, secret: &ExternalSecret) {
        let slot = self.slot(secret);
        let mut state = lock(&slot.state);
        if state
            .held
            .as_ref()
            .is_some_and(|held| held.lease_id.is_none())
        {
            state.held = None;
        }
    }

    pub fn generation(&self, secret: &ExternalSecret) -> u64 {
        lock(&self.slot(secret).state).clock.read(Instant::now())
    }

    pub fn leases(&self) -> Vec<LeaseInfo> {
        let now = Instant::now();
        lock(&self.leases)
            .iter()
            .filter(|live| live.expires > now)
            .map(|live| LeaseInfo {
                secret: live.secret.clone(),
                username: live.username.clone(),
                remaining: live.expires - now,
                renewable: live.lease.renewable,
            })
            .collect()
    }

    pub fn has_leases(&self) -> bool {
        !lock(&self.leases).is_empty()
    }

    /// Give every login back. Returns how many the server did not confirm;
    /// those end by themselves when their time runs out.
    pub async fn revoke_all(self: Arc<Self>) -> usize {
        let leases = std::mem::take(&mut *lock(&self.leases));
        for live in &leases {
            let slot = self.slot(&live.secret);
            let mut state = lock(&slot.state);
            state.held = None;
            state.clock.ends = Some(Instant::now());
        }
        let outcomes =
            futures::future::join_all(leases.iter().map(|live| self.provider.revoke(&live.lease)))
                .await;
        outcomes
            .into_iter()
            .filter(|outcome| {
                if let Err(error) = outcome {
                    tracing::warn!(%error, "a database login lease could not be revoked");
                }
                outcome.is_err()
            })
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::StudioError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Counts {
        fetched: AtomicUsize,
        revoked: AtomicUsize,
        down: std::sync::atomic::AtomicBool,
    }

    struct Fake {
        counts: Arc<Counts>,
        lease: Option<Duration>,
    }

    #[async_trait::async_trait]
    impl Provider for Fake {
        async fn fetch(&self, _: &ExternalSecret) -> StudioResult<Fetched> {
            if self.counts.down.load(Ordering::SeqCst) {
                return Err(StudioError::Connection("down".into()));
            }
            let n = self.counts.fetched.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok(Fetched {
                credentials: ExternalCredentials {
                    username: Some(format!("u{n}")),
                    password: format!("p{n}"),
                },
                lease: self.lease.map(|ttl| Lease {
                    id: format!("l{n}"),
                    address: String::new(),
                    namespace: None,
                    token: String::new(),
                    owns_token: false,
                    renewable: false,
                    ttl,
                }),
            })
        }
        async fn renew(&self, lease: &Lease) -> StudioResult<Duration> {
            Ok(lease.ttl)
        }
        async fn revoke(&self, _: &Lease) -> StudioResult<()> {
            self.counts.revoked.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn broker(lease: Option<Duration>) -> (Arc<Broker>, Arc<Counts>, ExternalSecret) {
        let counts = Arc::new(Counts::default());
        let broker = Broker::new(Box::new(Fake {
            counts: counts.clone(),
            lease,
        }));
        let secret = ExternalSecret::parse("op://v/i/f").unwrap();
        (Arc::new(broker), counts, secret)
    }

    #[tokio::test]
    async fn connections_opened_together_share_one_read() {
        let (broker, counts, secret) = broker(None);
        let (a, b) = tokio::join!(
            broker.clone().resolve(secret.clone()),
            broker.clone().resolve(secret.clone())
        );
        assert_eq!(a.unwrap(), b.unwrap());
        assert_eq!(counts.fetched.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_refused_secret_is_read_again_and_never_served_when_that_fails() {
        let (broker, counts, secret) = broker(None);
        let first = broker.clone().resolve(secret.clone()).await.unwrap();
        broker.refused(&secret, &first);
        counts.down.store(true, Ordering::SeqCst);
        assert!(broker.clone().resolve(secret.clone()).await.is_err());
        counts.down.store(false, Ordering::SeqCst);
        let second = broker.clone().resolve(secret.clone()).await.unwrap();
        assert_ne!(first, second);
        // A late refusal of the old one does not throw away the new one.
        broker.refused(&secret, &first);
        assert_eq!(broker.clone().resolve(secret).await.unwrap(), second);
    }

    #[tokio::test]
    async fn a_new_lease_starts_a_new_generation() {
        let (broker, counts, secret) = broker(Some(Duration::from_secs(3600)));
        assert_eq!(broker.generation(&secret), 0);
        let first = broker.clone().resolve(secret.clone()).await.unwrap();
        assert_eq!(broker.generation(&secret), 0);
        broker.refused(&secret, &first);
        // Read before the new login exists, a pool key already matches it.
        assert_eq!(broker.generation(&secret), 1);
        broker.clone().resolve(secret.clone()).await.unwrap();
        assert_eq!(broker.generation(&secret), 1);
        assert_eq!(broker.leases().len(), 2);
        assert_eq!(broker.clone().revoke_all().await, 0);
        assert_eq!(counts.revoked.load(Ordering::SeqCst), 2);
        assert!(!broker.has_leases());
        assert_eq!(broker.generation(&secret), 2);
    }

    #[tokio::test]
    async fn only_the_lease_in_use_is_renewed() {
        let (broker, _, secret) = broker(Some(Duration::from_secs(3600)));
        let first = broker.clone().resolve(secret.clone()).await.unwrap();
        let lease = lock(&broker.leases)[0].lease.clone();
        let slot = broker.slot(&secret);
        assert_eq!(broker.renew(&slot, &lease).await, Some(Ok(lease.ttl)));
        broker.refused(&secret, &first);
        assert_eq!(broker.renew(&slot, &lease).await, None);
    }

    #[test]
    fn a_lease_ends_a_little_early() {
        let now = Instant::now();
        let mut clock = LeaseClock::default();
        clock.started(now, Duration::from_secs(100));
        assert!(clock.live(now + Duration::from_secs(89)));
        assert!(!clock.live(now + Duration::from_secs(90)));
        assert_eq!(clock.read(now + Duration::from_secs(90)), 1);
    }
}
