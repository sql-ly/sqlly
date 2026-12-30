//! Producer arms for the cloud warehouses.
//!
//! Each one signs in, opens a client, registers a cancel that also stops the
//! work on the server (an abandoned query there keeps costing money) and
//! streams the run. A run that fails is never sent again from here: only the
//! drivers know whether the server already has it.

use std::future::Future;
use std::sync::Arc;

use sqlly_core::{ConnectionProfile, EventBus, RowSender, SessionId, StudioError, StudioResult};

use super::producer::{CancelSlot, ReleaseHook, disarm, warm_failure_is_retryable};
use crate::cloud_auth::{self, warehouse::signed_in};
use crate::tds_pool::PgPool;

/// Put a cancel into the slot. `prepare` runs when Cancel is pressed and
/// releases the driver at once; what it returns asks the server to stop and
/// reports the outcome to the run's Messages.
fn register<F>(
    cancel_slot: &CancelSlot,
    events: &EventBus,
    prepare: impl FnOnce(EventBus) -> F + Send + 'static,
) where
    F: Future<Output = ()> + Send + 'static,
{
    let events = events.clone();
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || {
        tokio::spawn(prepare(events));
    }));
}

pub(super) async fn run_snowflake(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &RowSender,
    session: Option<&str>,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    use sqlly_engines::snowflake::{self, TokenSource};
    let ready = signed_in(profile).await?;
    let source = ready.minted_here.then(|| {
        Arc::new(cloud_auth::snowflake::ProfileTokenSource::new(profile)) as Arc<dyn TokenSource>
    });
    let client = snowflake::open_client_with(&ready.profile, session, source).await?;
    let handle = snowflake::cancel_handle(&client);
    register(cancel_slot, events, move |events| {
        let running: Option<SessionId> = handle.running_session();
        let cancel = handle.cancel();
        async move {
            snowflake::publish_cancel_outcome(&events, running, &cancel.await);
        }
    });
    let _release = ReleaseHook(cancel_slot);
    snowflake::execute_on_client(&client, &ready.profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

pub(super) async fn run_bigquery(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    use sqlly_engines::bigquery::{self, TokenSource};
    let ready = signed_in(profile).await?;
    let source = ready.minted_here.then(|| {
        Arc::new(cloud_auth::bigquery::ProfileTokenSource::new(
            profile.clone(),
        )) as Arc<dyn TokenSource>
    });
    let client = bigquery::open_client_with(&ready.profile, source).await?;
    let handle = bigquery::cancel_handle(&client);
    register(cancel_slot, events, move |events| {
        let running: Option<SessionId> = handle.running_session();
        let cancel = handle.cancel();
        async move {
            bigquery::publish_cancel_outcome(&events, running, &cancel.await);
        }
    });
    let _release = ReleaseHook(cancel_slot);
    bigquery::execute_on_client(&client, &ready.profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

pub(super) async fn run_databricks(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    use sqlly_engines::databricks;
    let ready = signed_in(profile).await?;
    let mut client = databricks::open_client(&ready.profile).await?;
    if ready.minted_here
        && let Some(refresher) = cloud_auth::databricks::token_refresher(&ready.profile)
    {
        client = client.with_token_refresher(refresher);
    }
    let handle = databricks::cancel_handle(&client);
    register(cancel_slot, events, move |events| {
        let running: Option<SessionId> = handle.running_session();
        let cancel = handle.cancel();
        async move {
            databricks::publish_cancel_outcome(&events, running, &cancel.await);
        }
    });
    let _release = ReleaseHook(cancel_slot);
    databricks::execute_on_client(&client, &ready.profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

/// Redshift keeps a session per tab, like PostgreSQL, so temporary tables and
/// `SET` last between runs.
pub(super) async fn run_redshift(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &RowSender,
    pool: &PgPool,
    session: Option<&str>,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    use sqlly_engines::redshift::{self, RedshiftClient};
    let register_cancel =
        |client: &RedshiftClient| register_redshift_cancel(client, events, cancel_slot);
    // Declared before any hook exists, so every way out drops it.
    let _release = ReleaseHook(cancel_slot);
    let key = PgPool::pool_key(session, profile);
    if let Some(warm) = pool.checkout(&key) {
        // Only a session that was already gone, with nothing sent on it, is
        // replaced by a new one.
        let mut probe = events.subscribe();
        // The cancel may need a second session, which needs the credential.
        let ready = signed_in(profile).await?;
        let client = RedshiftClient::from_pooled(warm, &ready.profile);
        register_cancel(&client);
        match redshift::execute_on_client(&client, &ready.profile, sql, events, Some(rows_tx)).await
        {
            Ok(()) => {
                if !disarm(cancel_slot)
                    && let Some(warm) = client.into_pooled()
                {
                    pool.checkin(key, warm);
                }
                return Ok(None);
            }
            Err(error) if warm_failure_is_retryable(&mut probe, &error) => {
                tracing::debug!(%error, "warm Redshift session was gone; opening a new one");
            }
            Err(error) => return Err(error),
        }
    }
    let ready = signed_in(profile).await?;
    let client = open_redshift(profile, &ready).await?;
    register_cancel(&client);
    redshift::execute_on_client(&client, &ready.profile, sql, events, Some(rows_tx)).await?;
    if !disarm(cancel_slot)
        && let Some(warm) = client.into_pooled()
    {
        pool.checkin(key, warm);
    }
    Ok(None)
}

pub(super) fn register_redshift_cancel(
    client: &sqlly_engines::redshift::RedshiftClient,
    events: &EventBus,
    cancel_slot: &CancelSlot,
) {
    use sqlly_engines::redshift;
    let handle = redshift::cancel_handle(client);
    register(cancel_slot, events, move |events| {
        let running: Option<SessionId> = handle.running_session();
        let cancel = handle.cancel();
        async move {
            redshift::publish_cancel_outcome(&events, running, &cancel.await);
        }
    });
}

/// A new session, signed in with `ready`'s credential.
pub(super) async fn open_redshift(
    profile: &ConnectionProfile,
    ready: &cloud_auth::warehouse::SignedIn<'_>,
) -> StudioResult<sqlly_engines::redshift::RedshiftClient> {
    match sqlly_engines::redshift::open_client(&ready.profile).await {
        Ok(client) => Ok(client),
        Err(error) => {
            // A refused temporary login must not be offered again. Nothing
            // reconnects here: repeated failures lock a Redshift account.
            if ready.minted_here
                && matches!(
                    error,
                    StudioError::Authentication(_) | StudioError::AuthenticationMessage(_)
                )
            {
                cloud_auth::redshift::forget_credentials(profile).await;
            }
            Err(error)
        }
    }
}
