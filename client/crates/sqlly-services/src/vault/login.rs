//! The secret SQLLY itself signs in to a provider with: an AppRole secret id
//! or a Conjur API key. It comes from the environment or the OS credential
//! store of this machine, and is never part of a reference.

use sha2::{Digest, Sha256};
use sqlly_core::external_secret::ExternalSecret;
use sqlly_core::{DisplayMessage, StudioError, StudioResult};

const KEYRING_SERVICE: &str = "SQLLY.vault-login";

/// Where the sign-in secret of a reference is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginState {
    /// The provider's own sign-in is used (`op`, `az`, AWS profile, token).
    NotNeeded,
    /// Read from this environment variable, which wins over a saved one.
    Environment(&'static str),
    Saved,
    Missing,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn variable(secret: &ExternalSecret) -> &'static str {
    match secret {
        ExternalSecret::CyberarkConjur { .. } => "CONJUR_AUTHN_API_KEY",
        _ => "VAULT_SECRET_ID",
    }
}

fn from_environment(secret: &ExternalSecret) -> Option<String> {
    std::env::var(variable(secret))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn store_error(error: keyring::Error) -> StudioError {
    let detail = error.to_string();
    StudioError::AuthenticationMessage(
        DisplayMessage::new(
            "workbench.vault.errors.credential_store",
            format!("The system credential store could not be used: {detail}"),
        )
        .with_arg("detail", detail),
    )
}

/// `None` when the reference needs no saved sign-in.
fn entry(secret: &ExternalSecret) -> StudioResult<Option<keyring::Entry>> {
    let Some(id) = secret.login_secret_id() else {
        return Ok(None);
    };
    keyring::Entry::new(KEYRING_SERVICE, &hex(&Sha256::digest(id.as_bytes())))
        .map(Some)
        .map_err(store_error)
}

fn saved(secret: &ExternalSecret) -> StudioResult<Option<String>> {
    let Some(entry) = entry(secret)? else {
        return Ok(None);
    };
    match entry.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(store_error(error)),
    }
}

/// Blocks: the credential store may ask the person.
pub fn state(secret: &ExternalSecret) -> StudioResult<LoginState> {
    if secret.login_secret_id().is_none() {
        return Ok(LoginState::NotNeeded);
    }
    if from_environment(secret).is_some() {
        return Ok(LoginState::Environment(variable(secret)));
    }
    Ok(match saved(secret)? {
        Some(_) => LoginState::Saved,
        None => LoginState::Missing,
    })
}

/// Save the sign-in secret in the OS credential store.
pub fn save(secret: &ExternalSecret, value: &str) -> StudioResult<()> {
    let value = value.trim();
    match entry(secret)? {
        Some(entry) if !value.is_empty() => entry.set_password(value).map_err(store_error),
        _ => Err(missing(secret)),
    }
}

/// Remove it. Removing one that is not there is not an error.
pub fn remove(secret: &ExternalSecret) -> StudioResult<()> {
    match entry(secret)?.map(|entry| entry.delete_credential()) {
        None | Some(Ok(()) | Err(keyring::Error::NoEntry)) => Ok(()),
        Some(Err(error)) => Err(store_error(error)),
    }
}

fn missing(secret: &ExternalSecret) -> StudioError {
    let name = variable(secret);
    StudioError::AuthenticationMessage(
        DisplayMessage::new(
            "workbench.vault.errors.login_missing",
            format!(
                "SQLLY has no sign-in secret for {}. Save it in the Secret managers tool, run sqlly-cli secrets login, or set {name}.",
                secret.provider_name()
            ),
        )
        .with_arg("provider", secret.provider_name())
        .with_arg("variable", name),
    )
}

pub(super) async fn read(secret: &ExternalSecret) -> StudioResult<String> {
    if let Some(value) = from_environment(secret) {
        return Ok(value);
    }
    let owned = secret.clone();
    let found = tokio::task::spawn_blocking(move || saved(&owned))
        .await
        .map_err(|error| StudioError::Authentication(error.to_string()))??;
    found.ok_or_else(|| missing(secret))
}
