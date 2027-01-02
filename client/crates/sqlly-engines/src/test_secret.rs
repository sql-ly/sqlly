//! A secret manager for unit tests. A process has only one, so they share it.

use sqlly_core::external_secret::{
    ExternalCredentials, ExternalSecret, ExternalSecretResolver, ResolveFuture, VaultLogin,
    VaultSecret, install,
};
use sqlly_core::{ConnectionProfile, StudioResult};
use std::sync::Mutex;

static READS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Fake;

impl Fake {
    fn answer(secret: &ExternalSecret) -> ExternalCredentials {
        READS.lock().unwrap().push(secret.key());
        ExternalCredentials {
            username: Some("leased".into()),
            password: "from the vault".into(),
        }
    }
}

impl ExternalSecretResolver for Fake {
    fn resolve<'a>(&'a self, secret: &'a ExternalSecret) -> ResolveFuture<'a> {
        Box::pin(async move { Ok(Self::answer(secret)) })
    }
    fn resolve_blocking(&self, secret: &ExternalSecret) -> StudioResult<ExternalCredentials> {
        Ok(Self::answer(secret))
    }
    fn refused(&self, _: &ExternalSecret, _: &ExternalCredentials) {}
    fn generation(&self, _: &ExternalSecret) -> u64 {
        0
    }
    fn approved(&self, _: &ConnectionProfile) -> bool {
        true
    }
}

/// A login for `127.0.0.1` whose password only the secret manager knows.
/// `role` must be the test's own, so that [`reads`] counts for it alone.
pub(crate) fn profile(role: &str) -> ConnectionProfile {
    install(Box::new(Fake));
    ConnectionProfile::sql_login("p", "127.0.0.1", "typed", secret(role).to_secret_ref())
}

/// How often the secret of `role` was read.
pub(crate) fn reads(role: &str) -> usize {
    let key = secret(role).key();
    READS
        .lock()
        .unwrap()
        .iter()
        .filter(|read| **read == key)
        .count()
}

fn secret(role: &str) -> ExternalSecret {
    ExternalSecret::HashicorpVault {
        address: "https://vault.example.com".into(),
        namespace: None,
        login: VaultLogin::Token,
        secret: VaultSecret::DatabaseDynamic {
            mount: "database".into(),
            role: role.into(),
        },
    }
}

/// A server that hangs up at once, and how many connections it has seen.
pub(crate) async fn silent_server() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = seen.clone();
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    (port, seen)
}
