//! Sign-ins that need no browser: a service principal, the Azure CLI, a
//! managed identity, the default order of those, and a pasted access token.
//!
//! Each is an Entra account like any other, told apart by the prefix of its
//! home account ID. What it needs to sign in again is one
//! [`StoredCredential`], kept in the same credential store entry as other
//! accounts' tokens. It is stored as an already expired token without a
//! refresh token, so the code that renews browser sign-ins can only ask for
//! a new sign-in and never sends the secret anywhere.

#[cfg(not(target_arch = "wasm32"))]
use base64::Engine;
#[cfg(not(target_arch = "wasm32"))]
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
#[cfg(not(target_arch = "wasm32"))]
use sha2::{Digest, Sha256};

use crate::security::token_flow::{
    AcquiredToken, HttpTransport, TokenFlowError, map_oauth_error, parse_token_response,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CredentialKind {
    ServicePrincipalSecret,
    ServicePrincipalCertificate,
    AzureCli,
    ManagedIdentity,
    /// Environment variables, then a managed identity, then the Azure CLI.
    DefaultChain,
    /// Held in memory only and gone when SQLLY closes.
    PastedToken,
}

impl CredentialKind {
    pub const ALL: [CredentialKind; 6] = [
        CredentialKind::ServicePrincipalSecret,
        CredentialKind::ServicePrincipalCertificate,
        CredentialKind::AzureCli,
        CredentialKind::ManagedIdentity,
        CredentialKind::DefaultChain,
        CredentialKind::PastedToken,
    ];

    /// Real home account IDs are `{object id}.{tenant id}`, which start with
    /// a GUID, so these prefixes never collide with one.
    fn prefix(self) -> &'static str {
        match self {
            CredentialKind::ServicePrincipalSecret => "sqlly.sp-secret.",
            CredentialKind::ServicePrincipalCertificate => "sqlly.sp-cert.",
            CredentialKind::AzureCli => "sqlly.az-cli.",
            CredentialKind::ManagedIdentity => "sqlly.managed-identity.",
            CredentialKind::DefaultChain => "sqlly.default.",
            CredentialKind::PastedToken => "sqlly.pasted.",
        }
    }

    pub fn home_account_id(self, subject: &str) -> String {
        format!("{}{}", self.prefix(), subject.trim().to_lowercase())
    }

    /// The kind and subject of an account, or `None` for a browser sign-in.
    pub fn of_home_account(home_account_id: &str) -> Option<(CredentialKind, &str)> {
        Self::ALL.into_iter().find_map(|kind| {
            home_account_id
                .strip_prefix(kind.prefix())
                .map(|subject| (kind, subject))
        })
    }

    /// Message key of the kind's name.
    pub fn label_key(self) -> &'static str {
        match self {
            CredentialKind::ServicePrincipalSecret => "connections.entra_other.kind_sp_secret",
            CredentialKind::ServicePrincipalCertificate => {
                "connections.entra_other.kind_sp_certificate"
            }
            CredentialKind::AzureCli => "connections.entra_other.kind_azure_cli",
            CredentialKind::ManagedIdentity => "connections.entra_other.kind_managed_identity",
            CredentialKind::DefaultChain => "connections.entra_other.kind_default",
            CredentialKind::PastedToken => "connections.entra_other.kind_pasted",
        }
    }
}

const STORED_TOKEN_TYPE: &str = "sqlly-credential";

/// What a non-browser account signs in with. No `Debug`: it holds secrets.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCredential {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// Path of a PEM file with the certificate and its private key. The file
    /// itself is read at each sign-in and not copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate_passphrase: Option<String>,
}

impl StoredCredential {
    pub fn to_entry(&self) -> Result<AcquiredToken, String> {
        Ok(AcquiredToken {
            access_token: serde_json::to_string(self).map_err(|e| e.to_string())?,
            refresh_token: None,
            access_token_expires_at: DateTime::<Utc>::UNIX_EPOCH,
            token_type: STORED_TOKEN_TYPE.to_string(),
            scope: None,
            id_token: None,
        })
    }

    /// `None` when the entry is a real token, not a credential.
    pub fn from_entry(entry: &AcquiredToken) -> Option<StoredCredential> {
        if entry.token_type != STORED_TOKEN_TYPE {
            return None;
        }
        serde_json::from_str(&entry.access_token).ok()
    }
}

/// The `…/.default` part of a scope list. Application sign-ins take exactly
/// one scope and refuse `offline_access` and `openid`.
pub fn default_scope(scope: &str) -> &str {
    scope.split_whitespace().next().unwrap_or(scope)
}

/// The resource a scope is for, as the managed identity endpoint wants it.
pub fn resource_of(scope: &str) -> &str {
    let scope = default_scope(scope);
    scope.strip_suffix("/.default").unwrap_or(scope)
}

/// A tenant ID or domain name that is safe in the token URL.
pub fn is_valid_tenant(tenant: &str) -> bool {
    !tenant.is_empty()
        && tenant.len() <= 253
        && !tenant.starts_with('.')
        && tenant
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

fn token_url(tenant: &str) -> Result<String, TokenFlowError> {
    if !is_valid_tenant(tenant) {
        return Err(TokenFlowError::InvalidResponse(
            "the tenant is not a tenant ID or domain name".to_string(),
        ));
    }
    Ok(format!(
        "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"
    ))
}

async fn client_credentials<T: HttpTransport + ?Sized>(
    transport: &T,
    url: &str,
    form: &[(&str, &str)],
    now: DateTime<Utc>,
) -> Result<AcquiredToken, TokenFlowError> {
    let response = transport.post_form(url, form).await?;
    if response.status >= 400 {
        return Err(map_oauth_error(&response.body));
    }
    parse_token_response(&response.body, now)
}

/// Client credentials grant with a secret.
/// <https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-client-creds-grant-flow>
pub async fn token_with_secret<T: HttpTransport + ?Sized>(
    transport: &T,
    tenant: &str,
    client_id: &str,
    secret: &str,
    scope: &str,
    now: DateTime<Utc>,
) -> Result<AcquiredToken, TokenFlowError> {
    let url = token_url(tenant)?;
    let form = [
        ("grant_type", "client_credentials"),
        ("client_id", client_id),
        ("client_secret", secret),
        ("scope", default_scope(scope)),
    ];
    client_credentials(transport, &url, &form, now).await
}

/// Client credentials grant with a signed assertion instead of a secret.
#[cfg(not(target_arch = "wasm32"))]
pub async fn token_with_certificate<T: HttpTransport + ?Sized>(
    transport: &T,
    tenant: &str,
    client_id: &str,
    pem: &str,
    passphrase: Option<&str>,
    scope: &str,
    now: DateTime<Utc>,
) -> Result<AcquiredToken, TokenFlowError> {
    let url = token_url(tenant)?;
    let assertion = client_assertion(pem, passphrase, client_id, &url, now)
        .map_err(TokenFlowError::InvalidResponse)?;
    let form = [
        ("grant_type", "client_credentials"),
        ("client_id", client_id),
        (
            "client_assertion_type",
            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
        ),
        ("client_assertion", assertion.as_str()),
        ("scope", default_scope(scope)),
    ];
    client_credentials(transport, &url, &form, now).await
}

/// The first PEM block whose label is `label`, with its BEGIN and END lines.
#[cfg(not(target_arch = "wasm32"))]
fn pem_block<'a>(pem: &'a str, label: &str) -> Option<&'a str> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let from = pem.find(&begin)?;
    let to = pem[from..].find(&end)? + from + end.len();
    Some(&pem[from..to])
}

/// A PS256 client assertion.
/// <https://learn.microsoft.com/en-us/entra/identity-platform/certificate-credentials>
#[cfg(not(target_arch = "wasm32"))]
fn client_assertion(
    pem: &str,
    passphrase: Option<&str>,
    client_id: &str,
    audience: &str,
    now: DateTime<Utc>,
) -> Result<String, String> {
    use rsa::pkcs8::DecodePrivateKey;

    let certificate = pem_block(pem, "CERTIFICATE").ok_or(
        "the file has no certificate. Use one PEM file with both the certificate and its private key",
    )?;
    let der: String = certificate
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .map(str::trim)
        .collect();
    let der = STANDARD
        .decode(der)
        .map_err(|_| "the certificate in the file cannot be read".to_string())?;

    let key = if let Some(block) = pem_block(pem, "ENCRYPTED PRIVATE KEY") {
        let passphrase = passphrase
            .filter(|p| !p.is_empty())
            .ok_or("the private key is encrypted. Enter its passphrase")?;
        rsa::PrivateKey::from_pkcs8_encrypted_pem(block, passphrase).map_err(|_| {
            "the passphrase is wrong or the key's encryption is not supported".to_string()
        })?
    } else if let Some(block) = pem_block(pem, "PRIVATE KEY") {
        rsa::PrivateKey::from_pkcs8_pem(block)
            .map_err(|_| "the private key is not an RSA key in PKCS#8 format".to_string())?
    } else if pem.contains("BEGIN RSA PRIVATE KEY") {
        return Err(
            "the private key is in the older PKCS#1 format. Convert it with: openssl pkcs8 -topk8 -in key.pem -out key.p8"
                .to_string(),
        );
    } else {
        return Err(
            "the file has no private key. Use one PEM file with both the certificate and its private key"
                .to_string(),
        );
    };

    let header = serde_json::json!({
        "alg": "PS256",
        "typ": "JWT",
        "x5t#S256": URL_SAFE_NO_PAD.encode(Sha256::digest(&der)),
    });
    let seconds = now.timestamp();
    let claims = serde_json::json!({
        "aud": audience,
        "iss": client_id,
        "sub": client_id,
        "jti": uuid::Uuid::new_v4().to_string(),
        "nbf": seconds,
        "iat": seconds,
        "exp": seconds + 600,
    });
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = key
        .pss_sign::<rsa::sha2::Sha256>(signed.as_bytes())
        .map_err(|e| format!("the private key could not sign: {e}"))?;
    Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// The token and expiry in `az account get-access-token -o json` output or a
/// managed identity reply. The first writes `accessToken` and a numeric
/// `expires_on` (absent before Azure CLI 2.54), the second `access_token`
/// and a text `expires_on`; both count seconds since 1970.
/// <https://learn.microsoft.com/en-us/cli/azure/account>
/// <https://learn.microsoft.com/en-us/entra/identity/managed-identities-azure-resources/how-to-use-vm-token>
pub fn parse_local_token(body: &str) -> Result<(String, Option<DateTime<Utc>>), TokenFlowError> {
    // The parse error is left out: it could quote part of the token.
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| TokenFlowError::InvalidResponse("not valid JSON".to_string()))?;
    let token = ["accessToken", "access_token"]
        .iter()
        .find_map(|key| v.get(*key)?.as_str())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| TokenFlowError::InvalidResponse("no access token in it".to_string()))?;
    let expires = v.get("expires_on").and_then(|x| {
        x.as_i64()
            .or_else(|| x.as_str().and_then(|s| s.trim().parse().ok()))
    });
    Ok((
        token.to_string(),
        expires.and_then(|secs| DateTime::from_timestamp(secs, 0)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::token_cache::{
        InMemoryTokenCacheStore, TokenCacheError, TokenCacheStore, mint_access_token_for_scope,
    };
    use crate::security::token_flow::{EntraTokenClient, HttpResponse};
    use std::sync::Mutex;

    type Sent = Vec<(String, Vec<(String, String)>)>;

    #[derive(Default)]
    struct Recorder(Mutex<Sent>);

    #[async_trait::async_trait]
    impl HttpTransport for Recorder {
        async fn post_form(
            &self,
            url: &str,
            form: &[(&str, &str)],
        ) -> Result<HttpResponse, TokenFlowError> {
            self.0.lock().unwrap().push((
                url.to_string(),
                form.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ));
            Ok(HttpResponse::new(
                200,
                r#"{"access_token":"AT","expires_in":3600,"token_type":"Bearer"}"#,
            ))
        }
    }

    #[test]
    fn kinds_survive_the_account_id_round_trip() {
        for kind in CredentialKind::ALL {
            let home = kind.home_account_id("ABC");
            assert_eq!(
                CredentialKind::of_home_account(&home),
                Some((kind, "abc")),
                "{home}"
            );
        }
        assert_eq!(
            CredentialKind::of_home_account("11111111-2222-3333-4444-555555555555.tid"),
            None
        );
    }

    #[tokio::test]
    async fn a_secret_signs_in_with_one_scope() {
        let t = Recorder::default();
        let token = token_with_secret(
            &t,
            "contoso.example",
            "app",
            "s3cret",
            "https://database.windows.net//.default offline_access openid profile",
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(token.access_token, "AT");
        let sent = t.0.lock().unwrap();
        assert_eq!(
            sent[0].0,
            "https://login.microsoftonline.com/contoso.example/oauth2/v2.0/token"
        );
        let scope = sent[0].1.iter().find(|(k, _)| k == "scope").unwrap();
        assert_eq!(scope.1, "https://database.windows.net//.default");
    }

    #[tokio::test]
    async fn a_tenant_cannot_change_the_address() {
        let t = Recorder::default();
        for tenant in ["", "a/b", "x@evil.example", "..", "a?b"] {
            assert!(
                token_with_secret(&t, tenant, "app", "s", "x/.default", Utc::now())
                    .await
                    .is_err(),
                "{tenant}"
            );
        }
        assert!(t.0.lock().unwrap().is_empty());
    }

    /// The browser renewal path must never send a stored secret.
    #[tokio::test]
    async fn a_stored_credential_is_never_used_as_a_token() {
        let store = InMemoryTokenCacheStore::new();
        let account = crate::security::azure::EntraAccountId::new("sqlly.sp-secret.app", "tid");
        let cache_ref = crate::security::azure::EntraTokenCacheRef::keychain(&account);
        let credential = StoredCredential {
            client_secret: Some("s3cret".into()),
            ..Default::default()
        };
        let entry = credential.to_entry().unwrap();
        store.store(&cache_ref, &entry).await.unwrap();
        let client = EntraTokenClient::new(Recorder::default(), "tid", "app", "scope");
        assert_eq!(
            mint_access_token_for_scope(&store, &cache_ref, &client, Utc::now())
                .await
                .unwrap_err(),
            TokenCacheError::InteractiveSignInRequired
        );
        assert!(StoredCredential::from_entry(&entry) == Some(credential));
        let real = AcquiredToken {
            token_type: "Bearer".into(),
            ..entry
        };
        assert!(StoredCredential::from_entry(&real).is_none());
    }

    #[test]
    fn an_assertion_verifies_and_names_the_certificate() {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let key = rsa::PrivateKey::new(&mut rand::rng(), 1024).unwrap();
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\r\n{}\r\n-----END CERTIFICATE-----\r\n{}",
            STANDARD.encode(b"certificate"),
            key.to_pkcs8_pem(LineEnding::CRLF).unwrap().as_str()
        );
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let jwt = client_assertion(&pem, None, "app", "https://aud", now).unwrap();
        let (signed, signature) = jwt.rsplit_once('.').unwrap();
        key.to_public_key()
            .pss_verify::<rsa::sha2::Sha256>(
                signed.as_bytes(),
                &URL_SAFE_NO_PAD.decode(signature).unwrap(),
            )
            .unwrap();
        let part = |i: usize| -> serde_json::Value {
            let text = signed.split('.').nth(i).unwrap();
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(text).unwrap()).unwrap()
        };
        assert_eq!(part(0)["alg"], "PS256");
        assert_eq!(
            part(0)["x5t#S256"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(b"certificate"))
        );
        assert_eq!(part(1)["iss"], "app");
        assert_eq!(part(1)["exp"], 1_700_000_600);
    }

    #[test]
    fn a_file_missing_a_part_says_which() {
        let now = Utc::now();
        let e = client_assertion("", None, "a", "b", now).unwrap_err();
        assert!(e.contains("no certificate"));
        let only = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----";
        let e = client_assertion(only, None, "a", "b", now).unwrap_err();
        assert!(e.contains("no private key"));
    }

    #[test]
    fn cli_and_managed_identity_replies_are_both_read() {
        let cli = r#"{"accessToken":"T","expiresOn":"2026-01-01 10:00:00.0","expires_on":1700000000,"tenant":"t"}"#;
        let (token, expires) = parse_local_token(cli).unwrap();
        assert_eq!(
            (token.as_str(), expires.unwrap().timestamp()),
            ("T", 1_700_000_000)
        );
        let imds = r#"{"access_token":"M","expires_on":"1700000000","token_type":"Bearer"}"#;
        assert_eq!(
            parse_local_token(imds).unwrap().1.unwrap().timestamp(),
            1_700_000_000
        );
        assert_eq!(parse_local_token(r#"{"accessToken":"T"}"#).unwrap().1, None);
        assert!(parse_local_token("{}").is_err());
    }

    #[test]
    fn the_resource_keeps_the_trailing_slash_sql_expects() {
        assert_eq!(
            resource_of("https://database.windows.net//.default offline_access"),
            "https://database.windows.net/"
        );
        assert_eq!(
            resource_of("https://api.fabric.microsoft.com/.default"),
            "https://api.fabric.microsoft.com"
        );
    }
}
