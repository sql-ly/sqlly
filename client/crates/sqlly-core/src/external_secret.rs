//! Passwords that live in a secret manager.
//!
//! A [`SecretRef`] with [`SecretProvider::External`] holds an
//! [`ExternalSecret`]: where a secret is, never the secret. The process that
//! opens the connection reads it through the installed
//! [`ExternalSecretResolver`]. Every driver starts with [`ready`] or
//! [`open`], so no caller has to know about secret managers.
//!
//! It fails closed. No resolver, a refused read, an empty answer or a missing
//! user name is an error, never an empty or older password.

use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::connection::ConnectionProvenance;
use crate::{
    AuthenticationType, ConnectionProfile, DisplayMessage, SecretProvider, SecretRef, StudioError,
    StudioResult,
};

/// Where a secret is. Secret-free, so it may be saved, exported and shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalSecret {
    /// Read with the 1Password CLI. Both references are `op://` ones.
    OnePassword {
        reference: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username_reference: Option<String>,
        /// Sign-in address, account id or shorthand; the CLI's default when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    HashicorpVault {
        address: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        #[serde(default)]
        login: VaultLogin,
        secret: VaultSecret,
    },
    AwsSecretsManager {
        /// Name or ARN.
        secret_id: String,
        region: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        /// JSON key of the password; the whole value when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password_field: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username_field: Option<String>,
    },
    AzureKeyVault {
        vault_url: String,
        secret: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        /// A second secret that holds the user name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username_secret: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tenant: Option<String>,
    },
    /// CyberArk Central Credential Provider.
    CyberarkCcp {
        address: String,
        app_id: String,
        safe: String,
        object: String,
        /// PEM file with the client certificate and its key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_cert_file: Option<String>,
        /// Take the account's user name as well.
        #[serde(default)]
        use_username: bool,
    },
    /// CyberArk Conjur / Secrets Manager.
    CyberarkConjur {
        address: String,
        account: String,
        /// `host/app` for a machine, or a user name.
        login: String,
        variable: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username_variable: Option<String>,
    },
}

/// How SQLLY signs in to HashiCorp Vault.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum VaultLogin {
    /// `VAULT_TOKEN`, or the token `vault login` left in `~/.vault-token`.
    #[default]
    Token,
    /// The secret id is kept apart from the reference, on this machine.
    AppRole {
        role_id: String,
        #[serde(default = "default_approle_mount")]
        mount: String,
    },
}

fn default_approle_mount() -> String {
    "approle".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum VaultSecret {
    Kv1 {
        mount: String,
        path: String,
        password_field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username_field: Option<String>,
    },
    Kv2 {
        mount: String,
        path: String,
        password_field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username_field: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u32>,
    },
    /// A temporary login (`creds`), new for every lease.
    DatabaseDynamic { mount: String, role: String },
    /// A login Vault rotates (`static-creds`).
    DatabaseStatic { mount: String, role: String },
}

fn problem(key: &'static str, english: impl Into<String>) -> DisplayMessage {
    DisplayMessage::new(key, english.into())
}

fn missing(field: &str) -> DisplayMessage {
    problem(
        "workbench.vault.errors.field_required",
        format!("The secret reference needs a value for {field}."),
    )
    .with_arg("field", field)
}

fn not_allowed(field: &str) -> DisplayMessage {
    problem(
        "workbench.vault.errors.field_not_allowed",
        format!("The value for {field} holds characters that are not allowed there."),
    )
    .with_arg("field", field)
}

/// The parsed address, or why no credential may go there.
/// Plain HTTP is for a server on this computer only.
fn checked_address(address: &str) -> Result<url::Url, DisplayMessage> {
    // The address is not repeated: it may hold a password someone pasted.
    let refused = || {
        problem(
            "workbench.vault.errors.address",
            "The server address is not usable. It must start with https:// and hold no user name, query or fragment; http:// is only for a server on this computer.",
        )
    };
    let url = url::Url::parse(address.trim()).map_err(|_| refused())?;
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(refused()),
    };
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if plain && (url.scheme() == "https" || (url.scheme() == "http" && loopback)) {
        Ok(url)
    } else {
        Err(refused())
    }
}

/// Key Vault hosts by cloud. A token for Azure goes nowhere else.
const AZURE_VAULT_SUFFIXES: [&str; 3] = [
    ".vault.azure.net",
    ".vault.azure.cn",
    ".vault.usgovcloudapi.net",
];

impl ExternalSecret {
    /// Read a reference: `op://vault/item/field`, or the JSON form.
    pub fn parse(text: &str) -> Result<Self, DisplayMessage> {
        let text = text.trim();
        let secret = if text.starts_with("op://") {
            Self::OnePassword {
                reference: text.to_string(),
                username_reference: None,
                account: None,
            }
        } else {
            serde_json::from_str(text).map_err(|_| {
                problem(
                    "workbench.vault.errors.invalid_reference",
                    "This secret reference is damaged, or a newer SQLLY made it. Edit the connection and choose the secret again.",
                )
            })?
        };
        match secret.problem() {
            Some(problem) => Err(problem),
            None => Ok(secret),
        }
    }

    /// The reference behind `secret_ref`; `None` for every other kind.
    pub fn of(secret_ref: &SecretRef) -> Option<Result<Self, DisplayMessage>> {
        (secret_ref.provider == SecretProvider::External).then(|| Self::parse(&secret_ref.key))
    }

    /// The reference a profile signs in with, if it has one.
    pub fn of_profile(profile: &ConnectionProfile) -> Option<Result<Self, DisplayMessage>> {
        profile.authentication.secret_ref().and_then(Self::of)
    }

    pub fn to_secret_ref(&self) -> SecretRef {
        SecretRef {
            provider: SecretProvider::External,
            key: self.key(),
        }
    }

    /// The stored form. Equal references have equal keys.
    pub fn key(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Product name, not translated.
    pub fn provider_name(&self) -> &'static str {
        match self {
            Self::OnePassword { .. } => "1Password",
            Self::HashicorpVault { .. } => "HashiCorp Vault",
            Self::AwsSecretsManager { .. } => "AWS Secrets Manager",
            Self::AzureKeyVault { .. } => "Azure Key Vault",
            Self::CyberarkCcp { .. } => "CyberArk Central Credential Provider",
            Self::CyberarkConjur { .. } => "CyberArk Conjur",
        }
    }

    /// Which server or account is asked, for grouping.
    pub fn place(&self) -> String {
        match self {
            Self::OnePassword { account, .. } => account.clone().unwrap_or_default(),
            Self::HashicorpVault {
                address, namespace, ..
            } => match namespace {
                Some(namespace) => format!("{address} ({namespace})"),
                None => address.clone(),
            },
            Self::AwsSecretsManager {
                region, profile, ..
            } => match profile {
                Some(profile) => format!("{region} ({profile})"),
                None => region.clone(),
            },
            Self::AzureKeyVault { vault_url, .. } => vault_url.clone(),
            Self::CyberarkCcp { address, .. } | Self::CyberarkConjur { address, .. } => {
                address.clone()
            }
        }
    }

    /// Which secret, in the provider's own words.
    pub fn item(&self) -> String {
        match self {
            Self::OnePassword { reference, .. } => reference.clone(),
            Self::HashicorpVault { secret, .. } => match secret {
                VaultSecret::Kv1 {
                    mount,
                    path,
                    password_field,
                    ..
                }
                | VaultSecret::Kv2 {
                    mount,
                    path,
                    password_field,
                    ..
                } => format!("{mount}/{path} ({password_field})"),
                VaultSecret::DatabaseDynamic { mount, role } => format!("{mount}/creds/{role}"),
                VaultSecret::DatabaseStatic { mount, role } => {
                    format!("{mount}/static-creds/{role}")
                }
            },
            Self::AwsSecretsManager {
                secret_id,
                password_field,
                ..
            } => match password_field {
                Some(field) => format!("{secret_id} ({field})"),
                None => secret_id.clone(),
            },
            Self::AzureKeyVault { secret, .. } => secret.clone(),
            Self::CyberarkCcp { safe, object, .. } => format!("{safe}/{object}"),
            Self::CyberarkConjur { variable, .. } => variable.clone(),
        }
    }

    /// Whether the user name comes from the secret manager too.
    pub fn supplies_username(&self) -> bool {
        match self {
            Self::OnePassword {
                username_reference, ..
            } => username_reference.is_some(),
            Self::HashicorpVault { secret, .. } => match secret {
                VaultSecret::Kv1 { username_field, .. }
                | VaultSecret::Kv2 { username_field, .. } => username_field.is_some(),
                VaultSecret::DatabaseDynamic { .. } | VaultSecret::DatabaseStatic { .. } => true,
            },
            Self::AwsSecretsManager { username_field, .. } => username_field.is_some(),
            Self::AzureKeyVault {
                username_secret, ..
            } => username_secret.is_some(),
            Self::CyberarkCcp { use_username, .. } => *use_username,
            Self::CyberarkConjur {
                username_variable, ..
            } => username_variable.is_some(),
        }
    }

    /// Names the machine secret (AppRole secret id, Conjur API key) this
    /// reference signs in with. It includes the address, so a secret saved
    /// for one server is never sent to another.
    pub fn login_secret_id(&self) -> Option<String> {
        match self {
            Self::HashicorpVault {
                address,
                namespace,
                login: VaultLogin::AppRole { role_id, mount },
                ..
            } => Some(format!(
                "vault|{}|{}|{mount}|{role_id}",
                address.trim().trim_end_matches('/'),
                namespace.as_deref().unwrap_or("")
            )),
            Self::CyberarkConjur {
                address,
                account,
                login,
                ..
            } => Some(format!(
                "conjur|{}|{account}|{login}",
                address.trim().trim_end_matches('/')
            )),
            _ => None,
        }
    }

    /// The first thing wrong with the reference, without contacting anyone.
    pub fn problem(&self) -> Option<DisplayMessage> {
        let blank = |fields: &[(&str, &str)]| {
            fields
                .iter()
                .find(|(_, value)| value.trim().is_empty())
                .map(|(name, _)| missing(name))
        };
        match self {
            Self::OnePassword {
                reference,
                username_reference,
                ..
            } => std::iter::once(reference)
                .chain(username_reference)
                .find(|reference| !is_op_reference(reference))
                .map(|reference| {
                    problem(
                        "workbench.vault.errors.op_reference",
                        format!("{reference} is not a 1Password reference. It looks like op://vault/item/field."),
                    )
                    .with_arg("reference", reference)
                }),
            Self::HashicorpVault {
                address,
                login,
                secret,
                ..
            } => {
                let login = match login {
                    VaultLogin::Token => None,
                    VaultLogin::AppRole { role_id, mount } => {
                        blank(&[("role_id", role_id.as_str()), ("mount", mount.as_str())])
                    }
                };
                let secret = match secret {
                    VaultSecret::Kv1 {
                        mount,
                        path,
                        password_field,
                        ..
                    }
                    | VaultSecret::Kv2 {
                        mount,
                        path,
                        password_field,
                        ..
                    } => blank(&[
                        ("mount", mount.as_str()),
                        ("path", path.as_str()),
                        ("password_field", password_field.as_str()),
                    ]),
                    VaultSecret::DatabaseDynamic { mount, role }
                    | VaultSecret::DatabaseStatic { mount, role } => {
                        blank(&[("mount", mount.as_str()), ("role", role.as_str())])
                    }
                };
                blank(&[("address", address.as_str())])
                    .or(login)
                    .or(secret)
                    .or_else(|| checked_address(address).err())
            }
            Self::AwsSecretsManager {
                secret_id, region, ..
            } => blank(&[("secret_id", secret_id.as_str()), ("region", region.as_str())]).or_else(|| {
                // The region becomes part of the host name.
                (!region
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
                .then(|| not_allowed("region"))
            }),
            Self::AzureKeyVault {
                tenant: Some(tenant),
                ..
            } if !tenant
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') =>
            {
                Some(not_allowed("tenant"))
            }
            Self::AzureKeyVault {
                vault_url, secret, ..
            } => blank(&[("vault_url", vault_url.as_str()), ("secret", secret.as_str())]).or_else(|| {
                let url = match checked_address(vault_url) {
                    Ok(url) => url,
                    Err(problem) => return Some(problem),
                };
                let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
                let known = url.scheme() == "https"
                    && AZURE_VAULT_SUFFIXES.iter().any(|end| host.ends_with(end));
                (!known).then(|| {
                    problem(
                        "workbench.vault.errors.azure_host",
                        format!("{host} is not an Azure Key Vault address, such as https://name.vault.azure.net."),
                    )
                    .with_arg("host", host)
                })
            }),
            Self::CyberarkCcp {
                address,
                app_id,
                safe,
                object,
                ..
            } => blank(&[
                ("address", address.as_str()),
                ("app_id", app_id.as_str()),
                ("safe", safe.as_str()),
                ("object", object.as_str()),
            ])
            .or_else(|| {
                // `;` and `=` would add conditions to the account query.
                [("safe", safe.as_str()), ("object", object.as_str())]
                    .iter()
                    .find(|(_, value)| value.contains([';', '=']))
                    .map(|(name, _)| not_allowed(name))
            })
            .or_else(|| checked_address(address).err()),
            Self::CyberarkConjur {
                address,
                account,
                login,
                variable,
                ..
            } => blank(&[
                ("address", address.as_str()),
                ("account", account.as_str()),
                ("login", login.as_str()),
                ("variable", variable.as_str()),
            ])
            .or_else(|| checked_address(address).err()),
        }
    }
}

/// `op://vault/item/[section/]field`, passed to the CLI as one argument.
fn is_op_reference(text: &str) -> bool {
    text.strip_prefix("op://").is_some_and(|rest| {
        let path = rest.split('?').next().unwrap_or_default();
        let parts: Vec<&str> = path.split('/').collect();
        (3..=4).contains(&parts.len())
            && parts.iter().all(|part| !part.trim().is_empty())
            && !text.chars().any(char::is_control)
    })
}

/// What a secret manager answered. Held in memory only.
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalCredentials {
    pub username: Option<String>,
    pub password: String,
}

impl std::fmt::Debug for ExternalCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ExternalCredentials(..)")
    }
}

pub type ResolveFuture<'a> =
    Pin<Box<dyn Future<Output = StudioResult<ExternalCredentials>> + Send + 'a>>;

/// Reads secrets. `sqlly-services` installs the only one.
pub trait ExternalSecretResolver: Send + Sync {
    fn resolve<'a>(&'a self, secret: &'a ExternalSecret) -> ResolveFuture<'a>;
    /// For the few callers that cannot wait asynchronously.
    fn resolve_blocking(&self, secret: &ExternalSecret) -> StudioResult<ExternalCredentials>;
    /// The server refused `credentials`: do not hand them out again.
    fn refused(&self, secret: &ExternalSecret, credentials: &ExternalCredentials);
    /// Changes when connections opened earlier must not be reused.
    fn generation(&self, secret: &ExternalSecret) -> u64;
    /// Whether the user agreed on this computer to send this secret to the
    /// profile's server. Asked for imported connections only.
    fn approved(&self, profile: &ConnectionProfile) -> bool;
}

static RESOLVER: OnceLock<Box<dyn ExternalSecretResolver>> = OnceLock::new();

/// Install the resolver of this process. The first one stays.
pub fn install(resolver: Box<dyn ExternalSecretResolver>) {
    let _ = RESOLVER.set(resolver);
}

fn resolver() -> StudioResult<&'static dyn ExternalSecretResolver> {
    RESOLVER.get().map(|r| &**r).ok_or_else(|| {
        StudioError::AuthenticationMessage(problem(
            "workbench.vault.errors.unavailable",
            "Secret managers cannot be read here, so this connection has no password to use.",
        ))
    })
}

/// The reference `profile` needs read, after the checks that need no network.
fn requested(profile: &ConnectionProfile) -> StudioResult<Option<ExternalSecret>> {
    let Some(secret) = ExternalSecret::of_profile(profile) else {
        return Ok(None);
    };
    let secret = secret.map_err(StudioError::InvalidProfileMessage)?;
    if profile.provenance == ConnectionProvenance::Imported && !resolver()?.approved(profile) {
        return Err(StudioError::AuthenticationMessage(
            problem(
                "workbench.vault.errors.not_approved",
                format!(
                    "This connection was imported and would send a secret from {} to {}. Check both in the Secret managers tool and allow it, or run sqlly-cli secrets allow.",
                    secret.provider_name(),
                    profile.server
                ),
            )
            .with_arg("provider", secret.provider_name())
            .with_arg("server", profile.server.clone()),
        ));
    }
    Ok(Some(secret))
}

/// A runtime copy of `profile` that signs in with `credentials`.
fn signed_in(
    profile: &ConnectionProfile,
    secret: &ExternalSecret,
    credentials: &ExternalCredentials,
) -> StudioResult<ConnectionProfile> {
    let refused = |key, english: String| {
        StudioError::AuthenticationMessage(
            problem(key, english).with_arg("provider", secret.provider_name()),
        )
    };
    if credentials.password.is_empty() {
        return Err(refused(
            "workbench.vault.errors.empty",
            format!("{} returned an empty password.", secret.provider_name()),
        ));
    }
    let mut ready = profile.clone();
    if secret.supplies_username()
        && let AuthenticationType::SqlLogin { username, .. } = &mut ready.authentication
    {
        *username = credentials
            .username
            .clone()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                refused(
                    "workbench.vault.errors.no_username",
                    format!("{} returned no user name.", secret.provider_name()),
                )
            })?;
    }
    if let Some(secret_ref) = ready.authentication.secret_ref_mut() {
        *secret_ref = SecretRef {
            provider: SecretProvider::InMemory,
            key: credentials.password.clone(),
        };
    }
    Ok(ready)
}

/// `profile` with its external secret read. Any other profile passes through
/// untouched. The result is for one connection attempt; never save it.
pub async fn ready(profile: &ConnectionProfile) -> StudioResult<Cow<'_, ConnectionProfile>> {
    let Some(secret) = requested(profile)? else {
        return Ok(Cow::Borrowed(profile));
    };
    let credentials = resolver()?.resolve(&secret).await?;
    signed_in(profile, &secret, &credentials).map(Cow::Owned)
}

/// [`ready`] for callers that cannot wait asynchronously. Blocks.
pub fn ready_blocking(profile: &ConnectionProfile) -> StudioResult<Cow<'_, ConnectionProfile>> {
    let Some(secret) = requested(profile)? else {
        return Ok(Cow::Borrowed(profile));
    };
    let credentials = resolver()?.resolve_blocking(&secret)?;
    signed_in(profile, &secret, &credentials).map(Cow::Owned)
}

type ConnectFuture<'a, T> = Pin<Box<dyn Future<Output = StudioResult<T>> + Send + 'a>>;

/// Whether `profile` reads a secret manager, once it is allowed to. A driver
/// that dials through a tunnel asks this and opens the tunnel before
/// [`open`], so a tunnel's refused sign-in is not taken for the database's.
pub fn is_wanted(profile: &ConnectionProfile) -> StudioResult<bool> {
    Ok(requested(profile)?.is_some())
}

/// Connect with `profile`'s secret read. When the server refuses it, read it
/// once more, and try again only if the answer changed: that is a password
/// rotated or a login revoked since it was read. The same password is never
/// sent twice, so this cannot lock an account.
pub async fn open<T, F>(profile: &ConnectionProfile, connect: F) -> StudioResult<T>
where
    F: for<'a> Fn(&'a ConnectionProfile) -> ConnectFuture<'a, T>,
{
    let Some(secret) = requested(profile)? else {
        return connect(profile).await;
    };
    let resolver = resolver()?;
    let first = resolver.resolve(&secret).await?;
    let ready = signed_in(profile, &secret, &first)?;
    let error = match connect(&ready).await {
        Err(error @ (StudioError::Authentication(_) | StudioError::AuthenticationMessage(_))) => {
            error
        }
        outcome => return outcome,
    };
    resolver.refused(&secret, &first);
    let second = resolver.resolve(&secret).await?;
    if second == first {
        return Err(error);
    }
    let ready = signed_in(profile, &secret, &second)?;
    connect(&ready).await
}

/// For [`crate::secret_resolver::resolve_secret`], which sees a reference but
/// neither its connection nor whether that connection was approved, and has
/// nowhere to put a user name. A driver that starts with [`ready`] or
/// [`open`] never gets here; anything else is refused.
pub(crate) fn not_read_here() -> StudioError {
    StudioError::AuthenticationMessage(problem(
        "workbench.vault.errors.not_usable_here",
        "A secret manager reference cannot be used for this kind of connection or setting. Enter the password itself.",
    ))
}

/// The generation of the login `secret` stands for. A pooled connection of
/// another generation signed in with a login that has ended.
pub fn generation(secret: &ExternalSecret) -> u64 {
    RESOLVER.get().map_or(0, |r| r.generation(secret))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers by the path of the reference, so tests can share the one
    /// resolver a process may have.
    struct Fake {
        refused: Mutex<Vec<String>>,
    }

    impl Fake {
        fn answer(&self, secret: &ExternalSecret) -> StudioResult<ExternalCredentials> {
            let item = secret.item();
            let rotated = self.refused.lock().unwrap().contains(&secret.key());
            if item.contains("denied") {
                return Err(StudioError::Authentication("denied".into()));
            }
            let password = match item {
                item if item.contains("blank") => String::new(),
                item if item.contains("rotates") && rotated => "new".to_string(),
                _ => "old".to_string(),
            };
            Ok(ExternalCredentials {
                username: (!secret.item().contains("nameless")).then(|| "leased".to_string()),
                password,
            })
        }
    }

    impl ExternalSecretResolver for Fake {
        fn resolve<'a>(&'a self, secret: &'a ExternalSecret) -> ResolveFuture<'a> {
            Box::pin(async move { self.answer(secret) })
        }
        fn resolve_blocking(&self, secret: &ExternalSecret) -> StudioResult<ExternalCredentials> {
            self.answer(secret)
        }
        fn refused(&self, secret: &ExternalSecret, _: &ExternalCredentials) {
            self.refused.lock().unwrap().push(secret.key());
        }
        fn generation(&self, _: &ExternalSecret) -> u64 {
            7
        }
        fn approved(&self, profile: &ConnectionProfile) -> bool {
            profile.server == "approved"
        }
    }

    fn install_fake() {
        install(Box::new(Fake {
            refused: Mutex::default(),
        }));
    }

    fn profile(role: &str) -> ConnectionProfile {
        let secret = ExternalSecret::HashicorpVault {
            address: "https://vault.example.com".into(),
            namespace: None,
            login: VaultLogin::Token,
            secret: VaultSecret::DatabaseDynamic {
                mount: "database".into(),
                role: role.into(),
            },
        };
        ConnectionProfile::sql_login("p", "db", "typed", secret.to_secret_ref())
    }

    fn login(profile: &ConnectionProfile) -> (String, SecretRef) {
        match &profile.authentication {
            AuthenticationType::SqlLogin {
                username,
                secret_ref,
            } => (username.clone(), secret_ref.clone()),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_leased_login_replaces_the_typed_one_in_the_runtime_copy_only() {
        install_fake();
        let saved = profile("app");
        let ready = ready(&saved).await.unwrap();
        let (username, secret_ref) = login(&ready);
        assert_eq!(
            (username.as_str(), secret_ref.key.as_str()),
            ("leased", "old")
        );
        let json = serde_json::to_string(&saved).unwrap();
        assert!(!json.contains("\"old\"") && !json.contains("leased"));
    }

    #[tokio::test]
    async fn nothing_usable_is_an_error_and_never_a_blank_password() {
        install_fake();
        for role in ["denied", "blank", "nameless"] {
            assert!(ready(&profile(role)).await.is_err(), "{role}");
            assert!(ready_blocking(&profile(role)).is_err(), "{role}");
        }
        let mut damaged = profile("app");
        damaged.authentication.secret_ref_mut().unwrap().key = "{}".into();
        assert!(ready(&damaged).await.is_err());
        assert!(
            damaged
                .authentication
                .secret_ref()
                .unwrap()
                .resolve()
                .is_err()
        );
        // The plain path knows neither the connection nor its approval.
        assert!(
            profile("app")
                .authentication
                .secret_ref()
                .unwrap()
                .resolve()
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_refused_login_is_tried_again_only_when_the_secret_changed() {
        install_fake();
        for (role, attempts, works) in [("rotates", 2, true), ("fixed", 1, false)] {
            let tries = AtomicUsize::new(0);
            let outcome = open(&profile(role), |ready| {
                tries.fetch_add(1, Ordering::SeqCst);
                let password = login(ready).1.key;
                Box::pin(async move {
                    if password == "new" {
                        Ok(())
                    } else {
                        Err(StudioError::Authentication("28P01".into()))
                    }
                })
            })
            .await;
            assert_eq!(outcome.is_ok(), works, "{role}");
            assert_eq!(tries.load(Ordering::SeqCst), attempts, "{role}");
        }
    }

    #[tokio::test]
    async fn an_imported_connection_sends_no_secret_before_it_is_allowed() {
        install_fake();
        let mut imported = profile("app");
        imported.provenance = ConnectionProvenance::Imported;
        assert!(ready(&imported).await.is_err());
        imported.server = "approved".into();
        assert!(ready(&imported).await.is_ok());
    }

    /// `SecretProvider` as every release before secret managers has it. One
    /// provider it does not know loses the whole connections file.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum ReleasedProvider {
        MacOsKeychain,
        Environment,
        InMemory,
    }

    #[derive(Serialize, Deserialize)]
    struct ReleasedSecretRef {
        provider: ReleasedProvider,
        key: String,
    }

    #[test]
    fn an_older_release_reads_and_keeps_a_reference() {
        let secret_ref = ExternalSecret::parse("op://Prod/Orders/password")
            .unwrap()
            .to_secret_ref();
        let written = serde_json::to_string(&secret_ref).unwrap();
        let released: ReleasedSecretRef = serde_json::from_str(&written).unwrap();
        // It looks the key up as a variable, finds none, and does not connect.
        assert_eq!(released.provider, ReleasedProvider::Environment);
        assert!(std::env::var(&released.key).is_err());
        let saved_again = serde_json::to_string(&released).unwrap();
        assert_eq!(
            serde_json::from_str::<SecretRef>(&saved_again).unwrap(),
            secret_ref
        );
    }

    #[test]
    fn other_secret_references_are_stored_as_before() {
        for provider in ["MacOsKeychain", "Environment", "InMemory"] {
            let text = format!(r#"{{"provider":"{provider}","key":"PGPASSWORD"}}"#);
            let secret_ref: SecretRef = serde_json::from_str(&text).unwrap();
            assert_ne!(secret_ref.provider, SecretProvider::External);
            assert_eq!(serde_json::to_string(&secret_ref).unwrap(), text);
        }
    }

    #[test]
    fn references_round_trip_and_reject_unknown_fields() {
        let secret = ExternalSecret::parse("op://Private/Prod DB/admin/password").unwrap();
        assert_eq!(ExternalSecret::parse(&secret.key()), Ok(secret));
        assert!(
            ExternalSecret::parse(
                r#"{"provider":"one_password","reference":"op://a/b/c","value":"x"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn hostile_references_are_refused_before_anything_is_contacted() {
        for text in [
            "op://only/two",
            "op://a//c",
            r#"{"provider":"hashicorp_vault","address":"http://vault.example.com","secret":{"kind":"database_dynamic","mount":"d","role":"r"}}"#,
            r#"{"provider":"hashicorp_vault","address":"https://u:p@vault.example.com","secret":{"kind":"database_dynamic","mount":"d","role":"r"}}"#,
            r#"{"provider":"azure_key_vault","vault_url":"https://vault.azure.net.evil.example","secret":"s"}"#,
            r#"{"provider":"azure_key_vault","vault_url":"http://localhost","secret":"s"}"#,
            r#"{"provider":"aws_secrets_manager","secret_id":"s","region":"x.evil.example/"}"#,
            r#"{"provider":"cyberark_ccp","address":"https://c.example.com","app_id":"a","safe":"s;Object=x","object":"o"}"#,
        ] {
            assert!(ExternalSecret::parse(text).is_err(), "{text}");
        }
        assert!(
            ExternalSecret::parse(
                r#"{"provider":"hashicorp_vault","address":"http://127.0.0.1:8200","secret":{"kind":"database_dynamic","mount":"d","role":"r"}}"#
            )
            .is_ok()
        );
    }

    #[test]
    fn a_machine_secret_is_bound_to_its_server() {
        let at = |address: &str| {
            ExternalSecret::CyberarkConjur {
                address: address.into(),
                account: "org".into(),
                login: "host/app".into(),
                variable: "v".into(),
                username_variable: None,
            }
            .login_secret_id()
        };
        assert_eq!(at("https://a.example.com/"), at("https://a.example.com"));
        assert_ne!(at("https://a.example.com"), at("https://b.example.com"));
    }
}
