//! Reads connection passwords from 1Password, HashiCorp Vault, AWS Secrets
//! Manager, Azure Key Vault and CyberArk when a connection opens.
//!
//! [`install`] gives `sqlly_core::external_secret` its resolver; the services
//! call it, so the app, the CLI, the bridge and the MCP server all have it.
//! Secrets stay in this process's memory. Reads and lease renewals run on one
//! runtime of their own: a lease must outlive the runtime of the query that
//! first needed it.

mod approval;
mod broker;
mod http;
mod login;
mod providers;
mod tool;

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use sqlly_core::external_secret::{
    ExternalCredentials, ExternalSecret, ExternalSecretResolver, ResolveFuture,
};
use sqlly_core::{ConnectionProfile, StudioError, StudioResult};

pub use approval::{approve, goes_through, needs_approval};
pub use broker::LeaseInfo;
pub use login::{LoginState, remove as remove_login, save as save_login, state as login_state};

use broker::Broker;

static RUNTIME: LazyLock<Result<tokio::runtime::Runtime, String>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("sqlly-secrets")
        .enable_all()
        .build()
        .map_err(|error| error.to_string())
});

static BROKER: LazyLock<Arc<Broker>> =
    LazyLock::new(|| Arc::new(Broker::new(Box::new(providers::Providers))));

fn runtime() -> StudioResult<&'static tokio::runtime::Runtime> {
    (*RUNTIME)
        .as_ref()
        .map_err(|error| StudioError::Authentication(error.clone()))
}

struct Resolver;

impl ExternalSecretResolver for Resolver {
    fn resolve<'a>(&'a self, secret: &'a ExternalSecret) -> ResolveFuture<'a> {
        Box::pin(async move {
            runtime()?
                .spawn(BROKER.clone().resolve(secret.clone()))
                .await
                .map_err(|error| StudioError::Authentication(error.to_string()))?
        })
    }

    fn resolve_blocking(&self, secret: &ExternalSecret) -> StudioResult<ExternalCredentials> {
        let (done, answer) = std::sync::mpsc::sync_channel(1);
        let read = BROKER.clone().resolve(secret.clone());
        runtime()?.spawn(async move {
            let _ = done.send(read.await);
        });
        answer
            .recv()
            .map_err(|error| StudioError::Authentication(error.to_string()))?
    }

    fn refused(&self, secret: &ExternalSecret, credentials: &ExternalCredentials) {
        BROKER.refused(secret, credentials);
    }

    fn generation(&self, secret: &ExternalSecret) -> u64 {
        BROKER.generation(secret)
    }

    fn approved(&self, profile: &ConnectionProfile) -> bool {
        approval::is_approved(profile)
    }
}

/// Make this process able to read secret references. Safe to call again.
pub fn install() {
    sqlly_core::external_secret::install(Box::new(Resolver));
}

/// What a test found. The password itself is not in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestReport {
    pub username: Option<String>,
    /// Time left on a temporary login; `None` for a plain secret.
    pub lease: Option<Duration>,
}

/// Read `secret` now, past the short cache, and say what came back.
pub async fn test(secret: &ExternalSecret) -> StudioResult<TestReport> {
    if let Some(problem) = secret.problem() {
        return Err(StudioError::InvalidProfileMessage(problem));
    }
    BROKER.forget_cached(secret);
    let credentials = Resolver.resolve(secret).await?;
    if credentials.password.is_empty() {
        return Err(http::malformed(secret.provider_name(), "a password"));
    }
    if secret.supplies_username() && credentials.username.is_none() {
        return Err(http::malformed(secret.provider_name(), "a user name"));
    }
    Ok(TestReport {
        username: credentials.username,
        lease: leases()
            .into_iter()
            .rfind(|lease| lease.secret == *secret)
            .map(|lease| lease.remaining),
    })
}

/// The temporary logins this process holds.
pub fn leases() -> Vec<LeaseInfo> {
    BROKER.leases()
}

/// Give temporary logins back before the process ends. Blocks for at most
/// `limit`, and not at all when there are none.
pub fn shutdown(limit: Duration) {
    if !BROKER.has_leases() {
        return;
    }
    let Ok(runtime) = runtime() else { return };
    let (done, finished) = std::sync::mpsc::sync_channel(1);
    runtime.spawn(async move {
        let _ = done.send(BROKER.clone().revoke_all().await);
    });
    if finished.recv_timeout(limit).is_err() {
        tracing::warn!("database login leases were not revoked in time");
    }
}
