//! The one place a warehouse connection gets its credential.
//!
//! The query producer and the connection manager both come through here, so
//! the editor, explorer, MCP server and CLI sign in alike. Nothing here opens
//! a browser: a sign-in that needs one ends in an error that says so, and the
//! app starts it from the user's own action.

use std::borrow::Cow;

use sqlly_core::warehouse::WarehouseAuth;
use sqlly_core::{AuthenticationType, ConnectionProfile, DatabaseType, StudioError, StudioResult};

/// A profile ready to dial, and whether this machine minted its credential.
pub struct SignedIn<'a> {
    pub profile: Cow<'a, ConnectionProfile>,
    /// False when the caller brought the credential. A relay host is handed
    /// one, and must not replace it with its own identity when it expires.
    pub minted_here: bool,
}

/// Refuse a warehouse whose driver is not switched on
/// ([`DatabaseType::has_native_driver`]). The app does not offer one, but an
/// imported, CLI or MCP profile can still name it.
pub fn require_driver(engine: DatabaseType) -> StudioResult<()> {
    if engine.is_cloud_warehouse() && !engine.has_native_driver() {
        return Err(StudioError::CapabilityNotSupported(format!(
            "{} has no native driver yet",
            engine.display_name()
        )));
    }
    Ok(())
}

fn browser_impersonate(profile: &ConnectionProfile) -> Option<&str> {
    match &profile.authentication {
        AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth { impersonate, .. }) => {
            impersonate
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        }
        _ => None,
    }
}

/// Build a BigQuery [`ProfileTokenSource`](super::bigquery::ProfileTokenSource)
/// wired with any browser OAuth service-account impersonation from `profile`.
pub fn bigquery_token_source(profile: &ConnectionProfile) -> super::bigquery::ProfileTokenSource {
    super::bigquery::ProfileTokenSource::new(profile.clone())
        .with_impersonate(browser_impersonate(profile).map(str::to_string))
}

/// Add the credential a warehouse sign-in needs to a runtime copy of
/// `profile`. A credential the profile already carries is kept; every other
/// kind of profile passes through.
pub async fn signed_in(profile: &ConnectionProfile) -> StudioResult<SignedIn<'_>> {
    let AuthenticationType::Warehouse(auth) = &profile.authentication else {
        return Ok(SignedIn {
            profile: Cow::Borrowed(profile),
            minted_here: false,
        });
    };
    if profile.runtime_cloud_iam_token.is_some() {
        return Ok(SignedIn {
            profile: Cow::Borrowed(profile),
            minted_here: false,
        });
    }
    // Checked before a credential exists, so none can reach a wrong host.
    if let Some(problem) = profile.validate_warehouse().into_iter().next() {
        return Err(StudioError::InvalidProfile(problem));
    }
    let mut ready = profile.clone();
    if matches!(auth, WarehouseAuth::RedshiftIam { .. }) {
        super::redshift::apply(&mut ready)
            .await
            .map_err(|error| StudioError::AuthenticationMessage(error.message()))?;
    } else {
        let token = match profile.database_type {
            DatabaseType::Snowflake => super::snowflake::token_for_profile(profile)
                .await
                .map_err(|error| StudioError::AuthenticationMessage(error.message()))?,
            DatabaseType::BigQuery => super::bigquery::token_for_profile_impersonating(
                profile,
                browser_impersonate(profile),
            )
            .await
            .map_err(super::bigquery::BigQueryAuthError::into_studio)?,
            DatabaseType::Databricks => super::databricks::token_for_profile(profile)
                .await
                .map_err(super::databricks::DatabricksAuthError::into_studio)?,
            DatabaseType::Kusto => super::azure::token_for_profile(profile)
                .await
                .map_err(super::azure::AzureAuthError::into_studio)?,
            _ => None,
        };
        ready.runtime_cloud_iam_token = token.map(|token| token.value);
    }
    Ok(SignedIn {
        profile: Cow::Owned(ready),
        minted_here: true,
    })
}

/// Refuse a statement that would wake a stopped Databricks warehouse, unless
/// the connection allows it. For callers that cannot ask the user.
pub async fn refuse_to_wake(profile: &ConnectionProfile) -> StudioResult<()> {
    use sqlly_core::warehouse::WarehouseSettings;
    use sqlly_engines::databricks::{self, api::WarehouseState};
    if profile.database_type != DatabaseType::Databricks
        || matches!(&profile.warehouse, Some(WarehouseSettings::Databricks(settings)) if settings.start_without_asking)
    {
        return Ok(());
    }
    require_driver(profile.database_type)?;
    let ready = signed_in(profile).await?;
    let client = databricks::open_client(&ready.profile).await?;
    match databricks::warehouse_status(&client).await?.state {
        WarehouseState::Running | WarehouseState::Starting => Ok(()),
        state => Err(StudioError::PermissionDenied(format!(
            "this query would start the SQL warehouse (now {}), which is billed; start it in SQLLY first, or allow this connection to start it without asking",
            state.code()
        ))),
    }
}

/// Whether `error` means the user has to sign in with the browser first.
pub fn needs_browser(error: &StudioError) -> bool {
    let StudioError::AuthenticationMessage(message) = error else {
        return false;
    };
    matches!(
        message.key(),
        Some(
            "services.snowflake.auth.sign_in_needed"
                | "services.cloud_auth.errors.bigquery_sign_in_needed"
                | "services.cloud_auth.errors.databricks_sign_in_needed"
        )
    )
}

/// Sign in through the system browser and keep the result for later runs.
/// Call this only for something the user just did.
pub async fn sign_in_with_browser(
    profile: &ConnectionProfile,
    open_url: impl FnOnce(&str) -> Result<(), String> + Send,
) -> StudioResult<()> {
    if let Some(problem) = profile.validate_warehouse().into_iter().next() {
        return Err(StudioError::InvalidProfile(problem));
    }
    match profile.database_type {
        DatabaseType::Snowflake => {
            let never = tokio_util::sync::CancellationToken::new();
            super::snowflake::sign_in(profile, open_url, &never)
                .await
                .map(drop)
                .map_err(|error| StudioError::AuthenticationMessage(error.message()))
        }
        DatabaseType::BigQuery => super::bigquery::sign_in_with_browser_impersonating(
            profile,
            browser_impersonate(profile),
            open_url,
            Default::default(),
        )
        .await
        .map(drop)
        .map_err(super::bigquery::BigQueryAuthError::into_studio),
        DatabaseType::Databricks => {
            super::databricks::sign_in_with_browser(profile, open_url, Default::default())
                .await
                .map(drop)
                .map_err(super::databricks::DatabricksAuthError::into_studio)
        }
        other => Err(StudioError::CapabilityNotSupported(format!(
            "{} has no browser sign-in",
            other.display_name()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::warehouse::WarehouseSettings;
    use sqlly_core::{DisplayMessage, SecretRef};

    fn service_principal(server: &str) -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::sql_login("w", server, "", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::Databricks;
        profile.warehouse = WarehouseSettings::default_for(DatabaseType::Databricks);
        if let Some(WarehouseSettings::Databricks(settings)) = &mut profile.warehouse {
            settings.warehouse_id = "abc".into();
        }
        profile.authentication = AuthenticationType::Warehouse(WarehouseAuth::ClientCredentials {
            client_id: "app".into(),
            secret_ref: SecretRef::empty_in_memory(),
        });
        profile
    }

    #[tokio::test]
    async fn a_credential_that_came_with_the_profile_is_kept() {
        let mut profile = service_principal("dbc-1.cloud.databricks.com");
        profile.runtime_cloud_iam_token = Some("handed over".into());
        let ready = signed_in(&profile).await.unwrap();
        assert!(!ready.minted_here);
        assert_eq!(
            ready.profile.runtime_cloud_iam_token.as_deref(),
            Some("handed over")
        );
    }

    #[tokio::test]
    async fn nothing_is_minted_for_a_look_alike_host() {
        let profile = service_principal("dbc-1.cloud.databricks.com.evil.test");
        assert!(matches!(
            signed_in(&profile).await,
            Err(StudioError::InvalidProfile(_))
        ));
        let opened = std::sync::atomic::AtomicBool::new(false);
        let outcome = sign_in_with_browser(&profile, |_| {
            opened.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(outcome.is_err());
        assert!(!opened.load(std::sync::atomic::Ordering::SeqCst));
    }

    fn azure(server: &str) -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::sql_login("k", server, "", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::Kusto;
        profile.authentication =
            AuthenticationType::Warehouse(WarehouseAuth::AzureServicePrincipal {
                tenant: "contoso.example".into(),
                client_id: "app".into(),
                secret_ref: SecretRef::empty_in_memory(),
            });
        profile
    }

    #[tokio::test]
    async fn an_azure_token_is_never_minted_for_a_look_alike_or_an_emulator() {
        assert!(matches!(
            signed_in(&azure("https://c.kusto.windows.net.evil.test")).await,
            Err(StudioError::InvalidProfile(_))
        ));
        let emulator = azure("http://localhost:8080");
        let ready = signed_in(&emulator).await.unwrap();
        assert_eq!(ready.profile.runtime_cloud_iam_token, None);
    }

    #[tokio::test]
    async fn other_sign_ins_pass_through() {
        let profile =
            ConnectionProfile::sql_login("pg", "db.example.com", "u", SecretRef::empty_in_memory());
        let ready = signed_in(&profile).await.unwrap();
        assert!(!ready.minted_here);
        assert_eq!(ready.profile.runtime_cloud_iam_token, None);
    }

    #[test]
    fn a_warehouse_is_refused_exactly_while_its_driver_is_off() {
        for engine in DatabaseType::ALL {
            assert_eq!(
                require_driver(engine).is_err(),
                engine.is_cloud_warehouse() && !engine.has_native_driver(),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn only_a_missing_browser_sign_in_asks_for_the_browser() {
        let error =
            |key: &'static str| StudioError::AuthenticationMessage(DisplayMessage::new(key, "x"));
        assert!(needs_browser(&error(
            "services.snowflake.auth.sign_in_needed"
        )));
        assert!(!needs_browser(&error(
            "services.snowflake.auth.key_unusable"
        )));
        assert!(!needs_browser(&StudioError::Authentication("x".into())));
    }

    #[test]
    fn bigquery_browser_oauth_impersonate_is_extracted_for_warehouse_auth() {
        let mut profile = ConnectionProfile::sql_login(
            "bq",
            "bigquery.googleapis.com",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::BigQuery;
        profile.authentication = AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth {
            client_id: "cid.apps.googleusercontent.com".into(),
            redirect_port: None,
            client_secret_ref: SecretRef::empty_in_memory(),
            impersonate: Some("  sa@proj.iam.gserviceaccount.com  ".into()),
        });
        assert_eq!(
            browser_impersonate(&profile),
            Some("sa@proj.iam.gserviceaccount.com")
        );
        let _source = bigquery_token_source(&profile);
    }
}
