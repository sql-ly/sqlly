//! Runs the sign-ins that need no browser (see
//! [`sqlly_services::security::entra_credential`]): checks a new one by
//! asking for a real token, saves it as an account, and mints tokens for it
//! afterwards.
//!
//! Secrets go to the OS credential store. A pasted token is held in this
//! process only. Neither is ever logged or put in an error.

use chrono::{DateTime, Utc};
use sqlly_fabric::discover::audience::{Audience, TokenClaims, TokenProblem, strip_bearer};
use sqlly_services::security::azure::EntraAccountProfile;
use sqlly_services::security::entra_credential::CredentialKind;
use std::collections::BTreeMap;

use crate::azure_http::ReqwestHttpTransport;
use crate::azure_keyring::KeyringTokenCacheStore;
use crate::azure_registry::EntraAccountRegistryStore;
use crate::azure_signin::SigninOutcome;
use crate::localization::{format, text};

/// What the "Other sign-in" form collected. No `Debug`: it holds secrets.
#[derive(Clone)]
pub struct NewCredential {
    pub kind: CredentialKind,
    pub tenant: String,
    pub client_id: String,
    pub secret: String,
    pub certificate_path: String,
    pub passphrase: String,
    pub token: String,
    /// Shown instead of the name in the token.
    pub display_name: String,
    /// The listed account this renews, when it renews one.
    pub replaces: Option<sqlly_services::security::azure::EntraAccountId>,
}

/// An access token and when it stops working.
type Minted = Result<(String, DateTime<Utc>), String>;

/// Pasted tokens by account ID.
static PASTED: parking_lot::Mutex<BTreeMap<String, String>> =
    parking_lot::Mutex::new(BTreeMap::new());

/// Drops the pasted token of an account that is being removed.
pub fn forget_pasted(account_id: &str) {
    PASTED.lock().remove(account_id);
}

fn kind_of(account: &EntraAccountProfile) -> Option<(CredentialKind, &str)> {
    CredentialKind::of_home_account(&account.home_account_id)
}

/// Whether the account might list Azure resources: every account but a
/// pasted token for another service.
pub fn can_reach_azure(account: &EntraAccountProfile) -> bool {
    match kind_of(account) {
        Some((CredentialKind::PastedToken, _)) => PASTED
            .lock()
            .get(&account.id.0)
            .and_then(|token| TokenClaims::read(token).ok())
            .is_some_and(|claims| Audience::classify(&claims.audience) == Some(Audience::Arm)),
        _ => true,
    }
}

/// The pasted token of `account_id`, if it is for `scope` and still valid.
fn pasted_token(account_id: &str, scope: &str, now: DateTime<Utc>) -> Minted {
    let token = PASTED
        .lock()
        .get(account_id)
        .cloned()
        .ok_or_else(|| text("connections.entra_other.pasted_gone"))?;
    let claims = TokenClaims::read(&token).map_err(token_problem)?;
    if claims.is_expired(now) {
        return Err(format(
            "connections.entra_other.pasted_expired",
            &[("expired_at", local_time(claims.expires_at))],
        ));
    }
    if let Some((have, need)) = claims.wrong_audience(scope) {
        return Err(format(
            "connections.entra_other.wrong_audience",
            &[
                ("token_service", have.label()),
                ("needed_service", need.label()),
                ("resource", need.resource()),
            ],
        ));
    }
    Ok((token, claims.expires_at))
}

fn token_problem(problem: TokenProblem) -> String {
    text(match problem {
        TokenProblem::NotAJwt => "connections.entra_other.not_a_token",
        TokenProblem::NoExpiry | TokenProblem::NoAudience => {
            "connections.entra_other.token_incomplete"
        }
    })
}

fn local_time(at: DateTime<Utc>) -> String {
    at.with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// When the account's sign-in ends, for the accounts list. `None` for kinds
/// that sign in again on their own.
pub fn expiry_note(account: &EntraAccountProfile, now: DateTime<Utc>) -> Option<String> {
    let (CredentialKind::PastedToken, _) = kind_of(account)? else {
        return None;
    };
    if !PASTED.lock().contains_key(&account.id.0) {
        return Some(text("connections.entra_other.note_paste_again"));
    }
    let expires = account.access_token_expires_at?;
    let key = if expires <= now {
        "connections.entra_other.note_expired"
    } else {
        "connections.entra_other.note_expires"
    };
    Some(format(key, &[("time", local_time(expires))]))
}

/// A token for `scope` from an account that signs in without a browser, or
/// `None` for an account that uses one.
pub async fn token_for_account(
    transport: &ReqwestHttpTransport,
    keyring: &KeyringTokenCacheStore,
    account: &EntraAccountProfile,
    scope: &str,
) -> Option<Minted> {
    let (kind, subject) = kind_of(account)?;
    if kind == CredentialKind::PastedToken {
        return Some(pasted_token(&account.id.0, scope, Utc::now()));
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (transport, keyring, subject);
        Some(Err(text("connections.entra_other.desktop_only")))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(native::token_for_account(transport, keyring, account, kind, subject, scope).await)
    }
}

/// Checks `request` and saves it as an account.
pub async fn add(
    transport: ReqwestHttpTransport,
    keyring: KeyringTokenCacheStore,
    registry: EntraAccountRegistryStore,
    request: NewCredential,
) -> Result<SigninOutcome, String> {
    if request.kind == CredentialKind::PastedToken {
        return add_pasted(&registry, &request, Utc::now());
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (transport, keyring);
        Err(text("connections.entra_other.desktop_only"))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        native::add(transport, keyring, registry, request).await
    }
}

fn add_pasted(
    registry: &EntraAccountRegistryStore,
    request: &NewCredential,
    now: DateTime<Utc>,
) -> Result<SigninOutcome, String> {
    let token = strip_bearer(&request.token);
    let claims = TokenClaims::read(token).map_err(token_problem)?;
    if claims.is_expired(now) {
        return Err(format(
            "connections.entra_other.pasted_expired",
            &[("expired_at", local_time(claims.expires_at))],
        ));
    }
    let who = claims
        .object_id
        .clone()
        .or_else(|| claims.app_id.clone())
        .unwrap_or_else(|| "unknown".to_string());
    // One entry per identity and service, so a SQL and a Fabric token of the
    // same person can both be held.
    let service = Audience::classify(&claims.audience);
    let service_id = service.map_or("other", |a| a.resource().trim_start_matches("https://"));
    let home = CredentialKind::PastedToken.home_account_id(&format!("{who}.{service_id}"));
    let service_name = service.map_or(claims.audience.as_str(), |a| a.label());
    let username = claims
        .username
        .clone()
        .or_else(|| claims.app_id.clone())
        .unwrap_or_default();
    let name = named(request, || {
        format(
            "connections.entra_other.pasted_name",
            &[("account", username.as_str()), ("service", service_name)],
        )
    });
    let mut profile = EntraAccountProfile::new(
        username.clone(),
        claims.tenant_id.clone().unwrap_or_default(),
        home,
        Some(name),
        now,
    );
    profile.access_token_expires_at = Some(claims.expires_at);
    PASTED
        .lock()
        .insert(profile.id.0.clone(), token.to_string());
    Ok(register(registry, profile, claims.expires_at))
}

/// The name the user typed, or `fallback`.
fn named(request: &NewCredential, fallback: impl FnOnce() -> String) -> String {
    match request.display_name.trim() {
        "" => fallback(),
        name => name.to_string(),
    }
}

fn register(
    registry: &EntraAccountRegistryStore,
    profile: EntraAccountProfile,
    expires_at: DateTime<Utc>,
) -> SigninOutcome {
    let profile_id = registry.upsert(profile.clone());
    SigninOutcome {
        profile_id,
        profile,
        access_token_expiry: Some(expires_at),
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use sqlly_services::security::entra_credential::{
        StoredCredential, default_scope, is_valid_tenant, parse_local_token, resource_of,
        token_with_certificate, token_with_secret,
    };
    use sqlly_services::security::token_cache::TokenCacheStore;
    use std::path::PathBuf;
    use std::time::Duration;

    const CLI_TIMEOUT: Duration = Duration::from_secs(30);
    const IMDS: &str = "http://169.254.169.254/metadata/identity/oauth2/token";

    /// Reads a certificate file; a PEM pair is a few KB.
    const MAX_CERTIFICATE_BYTES: u64 = 1024 * 1024;

    pub(super) async fn token_for_account(
        transport: &ReqwestHttpTransport,
        keyring: &KeyringTokenCacheStore,
        account: &EntraAccountProfile,
        kind: CredentialKind,
        subject: &str,
        scope: &str,
    ) -> Minted {
        let stored = match kind {
            CredentialKind::ServicePrincipalSecret
            | CredentialKind::ServicePrincipalCertificate => keyring
                .load(&account.token_cache_ref)
                .await
                .map_err(|e| crate::localization::message(e.message()))?
                .and_then(|entry| StoredCredential::from_entry(&entry))
                .ok_or_else(|| text("connections.entra_other.secret_gone"))?,
            _ => StoredCredential::default(),
        };
        let minted = mint(transport, kind, &account.tenant_id, subject, &stored, scope).await?;
        // `az login` as someone else, or changed variables, must not quietly
        // turn this account into another one.
        if matches!(
            kind,
            CredentialKind::AzureCli | CredentialKind::DefaultChain
        ) {
            let now_as = TokenClaims::read(&minted.0).map_err(token_problem)?;
            if !now_as
                .object_id
                .as_deref()
                .is_some_and(|oid| oid.eq_ignore_ascii_case(subject))
            {
                return Err(format(
                    "connections.entra_other.identity_changed",
                    &[
                        ("account", account.username.as_str()),
                        (
                            "current",
                            now_as
                                .username
                                .as_deref()
                                .or(now_as.app_id.as_deref())
                                .unwrap_or("?"),
                        ),
                    ],
                ));
            }
        }
        Ok(minted)
    }

    pub(super) async fn add(
        transport: ReqwestHttpTransport,
        keyring: KeyringTokenCacheStore,
        registry: EntraAccountRegistryStore,
        request: NewCredential,
    ) -> Result<SigninOutcome, String> {
        let kind = request.kind;
        let optional = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
        let stored = StoredCredential {
            client_secret: (kind == CredentialKind::ServicePrincipalSecret)
                .then(|| request.secret.trim().to_string()),
            certificate_path: (kind == CredentialKind::ServicePrincipalCertificate)
                .then(|| request.certificate_path.trim().to_string()),
            certificate_passphrase: (kind == CredentialKind::ServicePrincipalCertificate)
                .then(|| optional(&request.passphrase))
                .flatten(),
        };
        let tenant = request.tenant.trim();
        if !tenant.is_empty() && !is_valid_tenant(tenant) {
            return Err(text("connections.entra_other.tenant_invalid"));
        }
        let client_id = request.client_id.trim();
        let try_scope =
            |scope: &'static str| mint(&transport, kind, tenant, client_id, &stored, scope);
        let checked = match try_scope(sqlly_fabric::plane::Plane::Fabric.scope()).await {
            // A tenant that never used Fabric does not know the service.
            Err(e) if e.contains("AADSTS500011") => {
                try_scope(sqlly_services::security::authorize_url::AZURE_SQL_SCOPE).await
            }
            other => other,
        };
        let (token, expires_at) = checked?;
        let claims = TokenClaims::read(&token).map_err(token_problem)?;

        let oid = claims.object_id.clone().unwrap_or_default();
        let subject = match kind {
            CredentialKind::ManagedIdentity if client_id.is_empty() => "system".to_string(),
            CredentialKind::AzureCli | CredentialKind::DefaultChain => oid,
            _ => client_id.to_string(),
        };
        let username = claims
            .username
            .clone()
            .or_else(|| claims.app_id.clone())
            .unwrap_or_else(|| subject.clone());
        let name = named(&request, || {
            format(
                "connections.entra_other.credential_name",
                &[
                    ("kind", text(kind.label_key())),
                    ("account", username.clone()),
                ],
            )
        });
        let mut profile = EntraAccountProfile::new(
            username,
            claims.tenant_id.unwrap_or_else(|| tenant.to_string()),
            kind.home_account_id(&subject),
            Some(name),
            Utc::now(),
        );
        profile.access_token_expires_at = Some(expires_at);
        if stored != StoredCredential::default() {
            keyring
                .store(&profile.token_cache_ref, &stored.to_entry()?)
                .await
                .map_err(|e| crate::localization::message(e.message()))?;
        }
        Ok(register(&registry, profile, expires_at))
    }

    async fn mint(
        transport: &ReqwestHttpTransport,
        kind: CredentialKind,
        tenant: &str,
        client_id: &str,
        stored: &StoredCredential,
        scope: &str,
    ) -> Minted {
        match kind {
            CredentialKind::ServicePrincipalSecret => {
                let secret = stored.client_secret.as_deref().unwrap_or_default();
                service_principal_secret(transport, tenant, client_id, secret, scope).await
            }
            CredentialKind::ServicePrincipalCertificate => {
                service_principal_certificate(
                    transport,
                    tenant,
                    client_id,
                    stored.certificate_path.as_deref().unwrap_or_default(),
                    stored.certificate_passphrase.as_deref(),
                    scope,
                )
                .await
            }
            CredentialKind::AzureCli => azure_cli(tenant, scope).await,
            CredentialKind::ManagedIdentity => {
                let client_id = Some(client_id).filter(|id| !id.is_empty() && *id != "system");
                managed_identity(client_id, scope).await
            }
            CredentialKind::DefaultChain => default_chain(transport, tenant, scope).await,
            CredentialKind::PastedToken => Err(text("connections.entra_other.pasted_gone")),
        }
    }

    async fn service_principal_secret(
        transport: &ReqwestHttpTransport,
        tenant: &str,
        client_id: &str,
        secret: &str,
        scope: &str,
    ) -> Minted {
        token_with_secret(transport, tenant, client_id, secret, scope, Utc::now())
            .await
            .map(|t| (t.access_token, t.access_token_expires_at))
            .map_err(|e| crate::localization::message(e.message()))
    }

    async fn service_principal_certificate(
        transport: &ReqwestHttpTransport,
        tenant: &str,
        client_id: &str,
        path: &str,
        passphrase: Option<&str>,
        scope: &str,
    ) -> Minted {
        let file_error = |error: String| {
            format(
                "connections.entra_other.certificate_unreadable",
                &[("path", path), ("error", error.as_str())],
            )
        };
        let size = std::fs::metadata(path)
            .map_err(|e| file_error(e.to_string()))?
            .len();
        if size > MAX_CERTIFICATE_BYTES {
            return Err(file_error(text("connections.entra_other.file_too_large")));
        }
        let pem = std::fs::read_to_string(path).map_err(|e| file_error(e.to_string()))?;
        token_with_certificate(
            transport,
            tenant,
            client_id,
            &pem,
            passphrase,
            scope,
            Utc::now(),
        )
        .await
        .map(|t| (t.access_token, t.access_token_expires_at))
        .map_err(|e| crate::localization::message(e.message()))
    }

    /// The token with its expiry, from the reply or else the token itself.
    fn with_expiry(body: &str) -> Minted {
        let (token, expires) =
            parse_local_token(body).map_err(|e| crate::localization::message(e.message()))?;
        let expires = match expires {
            Some(at) => at,
            None => TokenClaims::read(&token).map_err(token_problem)?.expires_at,
        };
        Ok((token, expires))
    }

    fn az_path() -> Option<PathBuf> {
        let name = if cfg!(windows) { "az.cmd" } else { "az" };
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        // An app started from the Dock or Start menu has a short PATH.
        if cfg!(windows) {
            for var in ["ProgramFiles", "ProgramFiles(x86)"] {
                if let Some(root) = std::env::var_os(var) {
                    dirs.push(
                        PathBuf::from(root)
                            .join("Microsoft SDKs")
                            .join("Azure")
                            .join("CLI2")
                            .join("wbin"),
                    );
                }
            }
        } else {
            dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from));
        }
        dirs.into_iter()
            // A relative entry could pick up a file from the working folder.
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    }

    async fn azure_cli(tenant: &str, scope: &str) -> Minted {
        if !crate::distribution::can_launch_user_programs() {
            return Err(crate::distribution::sandbox_blocked_message(text(
                CredentialKind::AzureCli.label_key(),
            )));
        }
        if !tenant.is_empty() && !is_valid_tenant(tenant) {
            return Err(text("connections.entra_other.tenant_invalid"));
        }
        let path = az_path().ok_or_else(|| text("connections.entra_other.az_missing"))?;
        let mut cmd = tokio::process::Command::new(&path);
        // Never the app's working folder, whose files the CLI could load.
        if let Some(folder) = path.parent() {
            cmd.current_dir(folder);
        }
        cmd.args(["account", "get-access-token", "--output", "json", "--scope"])
            .arg(default_scope(scope));
        if !tenant.is_empty() {
            cmd.args(["--tenant", tenant]);
        }
        cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
        #[cfg(windows)]
        {
            cmd.creation_flags(0x0800_0000);
        }
        let failed = |detail: String| {
            format(
                "connections.entra_other.az_failed",
                &[("error", detail.as_str())],
            )
        };
        let output = crate::tokio_handle()
            .spawn(async move { tokio::time::timeout(CLI_TIMEOUT, cmd.output()).await })
            .await
            .map_err(|e| failed(e.to_string()))?
            .map_err(|_| text("connections.entra_other.az_timeout"))?
            .map_err(|e| failed(e.to_string()))?;
        if !output.status.success() {
            // Standard error only: standard output is where a token would be.
            let detail: String = String::from_utf8_lossy(&output.stderr)
                .trim()
                .chars()
                .take(400)
                .collect();
            return Err(failed(detail));
        }
        with_expiry(&String::from_utf8_lossy(&output.stdout))
    }

    /// The identity of the Azure virtual machine SQLLY runs on. The address
    /// is link-local and answers over plain HTTP on that machine only.
    async fn managed_identity(client_id: Option<&str>, scope: &str) -> Minted {
        let mut query = vec![
            ("api-version".to_string(), "2018-02-01".to_string()),
            ("resource".to_string(), resource_of(scope).to_string()),
        ];
        if let Some(id) = client_id {
            query.push(("client_id".to_string(), id.to_string()));
        }
        let url = url_with_query(IMDS, &query);
        let not_here = || text("connections.entra_other.no_managed_identity");
        let request = async move {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(15))
                .build()
                .ok()?;
            let reply = client
                .get(url)
                .header("Metadata", "true")
                .send()
                .await
                .ok()?;
            let status = reply.status().as_u16();
            Some((status, reply.text().await.ok()?))
        };
        let (status, body) = crate::tokio_handle()
            .spawn(request)
            .await
            .ok()
            .flatten()
            .ok_or_else(not_here)?;
        if status != 200 {
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("error_description")?.as_str().map(str::to_string))
                .unwrap_or_else(|| std::format!("HTTP {status}"));
            return Err(format(
                "connections.entra_other.managed_identity_refused",
                &[("error", detail.as_str())],
            ));
        }
        with_expiry(&body)
    }

    fn url_with_query(base: &str, query: &[(String, String)]) -> String {
        let encode = |value: &str| -> String {
            value
                .bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        (b as char).to_string()
                    }
                    _ => std::format!("%{b:02X}"),
                })
                .collect()
        };
        let pairs: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
            .collect();
        format!("{base}?{}", pairs.join("&"))
    }

    fn env(name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    /// The order Azure SDKs try on a developer machine or server, limited to
    /// the parts SQLLY can use. Every part that was set up but failed is
    /// named, so the answer is never just the last one's.
    async fn default_chain(transport: &ReqwestHttpTransport, tenant: &str, scope: &str) -> Minted {
        let mut tried = Vec::new();
        if let (Some(env_tenant), Some(client_id)) =
            (env("AZURE_TENANT_ID"), env("AZURE_CLIENT_ID"))
        {
            let attempt = if let Some(secret) = env("AZURE_CLIENT_SECRET") {
                Some(
                    service_principal_secret(transport, &env_tenant, &client_id, &secret, scope)
                        .await,
                )
            } else if let Some(path) = env("AZURE_CLIENT_CERTIFICATE_PATH") {
                let passphrase = env("AZURE_CLIENT_CERTIFICATE_PASSWORD");
                Some(
                    service_principal_certificate(
                        transport,
                        &env_tenant,
                        &client_id,
                        &path,
                        passphrase.as_deref(),
                        scope,
                    )
                    .await,
                )
            } else {
                None
            };
            match attempt {
                Some(Ok(minted)) => return Ok(minted),
                // Set up on purpose: do not fall through to someone else.
                Some(Err(error)) => return Err(error),
                None => {}
            }
        }
        match managed_identity(env("AZURE_CLIENT_ID").as_deref(), scope).await {
            Ok(minted) => return Ok(minted),
            Err(error) => tried.push(error),
        }
        match azure_cli(tenant, scope).await {
            Ok(minted) => return Ok(minted),
            Err(error) => tried.push(error),
        }
        Err(tried.join("\n"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_resource_is_encoded_in_the_address() {
            assert_eq!(
                url_with_query(IMDS, &[("resource".into(), "https://a.b/".into())]),
                "http://169.254.169.254/metadata/identity/oauth2/token?resource=https%3A%2F%2Fa.b%2F"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn token(audience: &str, expires: i64) -> String {
        let payload = serde_json::json!({
            "aud": audience, "exp": expires, "oid": "OID-1", "tid": "TID", "upn": "dana@larkspur.example",
        });
        format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(payload.to_string()))
    }

    fn request(token: String) -> NewCredential {
        NewCredential {
            kind: CredentialKind::PastedToken,
            tenant: String::new(),
            client_id: String::new(),
            secret: String::new(),
            certificate_path: String::new(),
            passphrase: String::new(),
            token,
            display_name: String::new(),
            replaces: None,
        }
    }

    #[test]
    fn a_pasted_token_stays_out_of_the_account_file_and_knows_its_service() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("accounts.json");
        let registry = EntraAccountRegistryStore::from_path(&file).unwrap();
        let now = Utc::now();
        let raw = token(
            "https://database.windows.net/",
            (now + chrono::Duration::hours(1)).timestamp(),
        );
        let outcome = add_pasted(&registry, &request(std::format!("Bearer {raw}")), now).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains(&raw));

        let id = &outcome.profile_id.0;
        let sql = "https://database.windows.net//.default";
        assert_eq!(pasted_token(id, sql, now).unwrap().0, raw);
        let fabric = pasted_token(id, "https://api.fabric.microsoft.com/.default", now);
        assert!(!fabric.unwrap_err().contains(&raw));
        assert!(pasted_token(id, sql, now + chrono::Duration::hours(2)).is_err());
        assert!(!can_reach_azure(&outcome.profile));

        forget_pasted(id);
        assert!(pasted_token(id, sql, now).is_err());
    }

    #[test]
    fn an_expired_or_unreadable_token_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let registry =
            EntraAccountRegistryStore::from_path(temp.path().join("accounts.json")).unwrap();
        let now = Utc::now();
        let old = token("https://storage.azure.com", now.timestamp() - 5);
        assert!(add_pasted(&registry, &request(old), now).is_err());
        assert!(add_pasted(&registry, &request("abc".into()), now).is_err());
        assert!(registry.list().is_empty());
    }
}
