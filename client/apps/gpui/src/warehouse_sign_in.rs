//! Sign-in for warehouse connections on the app's user-started paths: use the
//! stored sign-in when it still works, else open the browser.

use sqlly_core::{ConnectionProfile, DisplayMessage};
use sqlly_services::cloud_auth::warehouse;

/// Whether `profile` needs [`ensure`] before it is used.
pub fn applies(profile: &ConnectionProfile) -> bool {
    profile.authentication.is_warehouse()
}

/// Sign in, opening the browser if nothing stored works. Call this only for
/// something the user just did: a connect, a run, Test Connection.
///
/// A direct connection comes back without the token. The services mint it per
/// run from what is cached now, which lets a long run renew it. Over a relay
/// the far side cannot mint one, so the token goes along.
pub async fn ensure(mut profile: ConnectionProfile) -> Result<ConnectionProfile, DisplayMessage> {
    warehouse::require_driver(profile.database_type).map_err(|error| error.message())?;
    // An older token would be kept as if the caller had brought it.
    profile.runtime_cloud_iam_token = None;
    profile.runtime_database_user = None;
    let direct = profile.route == sqlly_core::connection::ConnectionRoute::Direct;
    crate::tokio_handle()
        .spawn(async move {
            let ready = match warehouse::signed_in(&profile).await {
                Err(error) if warehouse::needs_browser(&error) => {
                    warehouse::sign_in_with_browser(&profile, |url| {
                        crate::browser_open::open_in_browser(url).map_err(|e| e.to_string())
                    })
                    .await?;
                    warehouse::signed_in(&profile).await?
                }
                other => other?,
            }
            .profile
            .into_owned();
            Ok(if direct { profile } else { ready })
        })
        .await
        .map_err(|error| DisplayMessage::raw(error.to_string()))?
        .map_err(|error: sqlly_core::StudioError| error.message())
}
