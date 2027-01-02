//! Where channel secrets live and what they look like.
//!
//! A secret is saved in the OS credential store, by hand or by `jobs secret
//! set`. A server without a credential store reads the same text from the
//! environment (`SQLLY_SECRET_<NAME>`) or from a file named after the secret
//! in `SQLLY_SECRETS_DIR`, the way containers mount secrets. SQLly never
//! writes either of those.

use std::path::Path;

use serde::Deserialize;

use super::DeliveryError;

pub const SERVICE: &str = "SQLLY.delivery";

/// Letters, digits, `-` and `_`: the name is also a file name and part of an
/// environment variable.
pub fn check_name(name: &str) -> Result<(), String> {
    let fine = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if fine {
        Ok(())
    } else {
        Err(format!(
            "'{}' is not a usable name; use up to 64 letters, digits, - and _",
            name.escape_debug()
        ))
    }
}

pub fn env_name(name: &str) -> String {
    format!(
        "SQLLY_SECRET_{}",
        name.to_ascii_uppercase().replace('-', "_")
    )
}

pub fn store(name: &str, value: &str) -> Result<(), String> {
    check_name(name)?;
    keyring::Entry::new(SERVICE, name)
        .and_then(|entry| entry.set_password(value))
        .map_err(|e| format!("the credential store did not take the secret: {e}"))
}

pub fn forget(name: &str) -> Result<(), String> {
    check_name(name)?;
    match keyring::Entry::new(SERVICE, name).and_then(|entry| entry.delete_credential()) {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("the credential store did not remove it: {e}")),
    }
}

/// The environment, then the secrets directory, then the credential store.
/// Blocking: the credential store may show a prompt.
pub fn read(name: &str) -> Result<Option<String>, String> {
    check_name(name)?;
    let folder = std::env::var_os("SQLLY_SECRETS_DIR");
    if let Some(text) = outside_store(
        name,
        std::env::var(env_name(name)).ok(),
        folder.as_deref().map(Path::new),
    )? {
        return Ok(Some(text));
    }
    match keyring::Entry::new(SERVICE, name).and_then(|entry| entry.get_password()) {
        Ok(text) => Ok(Some(text)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("the credential store could not be read: {e}")),
    }
}

fn outside_store(
    name: &str,
    env: Option<String>,
    folder: Option<&Path>,
) -> Result<Option<String>, String> {
    if let Some(text) = env.filter(|text| !text.is_empty()) {
        return Ok(Some(text));
    }
    let Some(folder) = folder else {
        return Ok(None);
    };
    let path = folder.join(name);
    match std::fs::read_to_string(&path) {
        // Editors and `echo` end a file with a line break.
        Ok(text) => Ok(Some(text.trim_end_matches(['\r', '\n']).to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} could not be read: {e}", path.display())),
    }
}

pub(super) async fn find(name: &str) -> Result<String, DeliveryError> {
    let owned = name.to_string();
    let found = tokio::task::spawn_blocking(move || read(&owned))
        .await
        .map_err(|e| DeliveryError::NotSent(e.to_string()))?;
    match found {
        Ok(Some(text)) => Ok(text),
        Ok(None) => Err(DeliveryError::MissingSecret),
        Err(reason) => Err(DeliveryError::NotSent(reason)),
    }
}

/// A webhook address. No `Debug`: the address is itself the secret.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Endpoint {
    pub url: String,
    /// Set by the user for a service inside their own network.
    #[serde(default)]
    pub allow_private: bool,
}

/// A Slack app's bot token, the only way Slack takes files.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SlackBot {
    pub token: String,
    pub channel: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MailSecurity {
    /// TLS from the first byte, usually port 465.
    Tls,
    /// Plain greeting, then an upgrade; usually port 587.
    Starttls,
    /// No encryption. Only inside a private network and without a password.
    None,
}

fn starttls() -> MailSecurity {
    MailSecurity::Starttls
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mailbox {
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default = "starttls")]
    pub security: MailSecurity,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    pub from: String,
    #[serde(default)]
    pub allow_private: bool,
}

/// The parser's own message can quote the text, so it is never passed on.
fn json<T: serde::de::DeserializeOwned>(text: &str, wants: &str) -> Result<T, DeliveryError> {
    serde_json::from_str(text)
        .map_err(|_| DeliveryError::NotSent(format!("the saved secret is not {wants}")))
}

/// A plain address, or `{"url": "https://…", "allow_private": true}`.
pub(super) fn endpoint(text: &str) -> Result<Endpoint, DeliveryError> {
    let text = text.trim();
    if text.starts_with('{') {
        return json(text, "a webhook address or JSON with url and allow_private");
    }
    Ok(Endpoint {
        url: text.to_string(),
        allow_private: false,
    })
}

pub(super) enum SlackSecret {
    Webhook(Endpoint),
    Bot(SlackBot),
}

pub(super) fn slack(text: &str) -> Result<SlackSecret, DeliveryError> {
    let trimmed = text.trim();
    let has_token = serde_json::from_str::<serde_json::Value>(trimmed)
        .is_ok_and(|value| value.get("token").is_some());
    if has_token {
        json(trimmed, "JSON with token and channel").map(SlackSecret::Bot)
    } else {
        endpoint(trimmed).map(SlackSecret::Webhook)
    }
}

pub(super) fn mailbox(text: &str) -> Result<Mailbox, DeliveryError> {
    json(
        text.trim(),
        "JSON with host, port, security, user, password and from",
    )
}

/// Whether `text` could work for a channel of this kind, checked when the
/// user saves it. The answer never repeats the text.
pub fn check(kind: &str, text: &str) -> Result<(), String> {
    let result = match kind {
        "slack" => match slack(text) {
            Ok(SlackSecret::Webhook(e)) => {
                super::webhook::check_url(&e.url, e.allow_private).map(|_| ())
            }
            Ok(SlackSecret::Bot(_)) => Ok(()),
            Err(e) => Err(e),
        },
        "teams" | "webhook" => endpoint(text)
            .and_then(|e| super::webhook::check_url(&e.url, e.allow_private).map(|_| ())),
        "email" => mailbox(text).and_then(|m| super::email::check_mailbox(&m)),
        other => return Err(format!("unknown channel kind '{other}'")),
    };
    result.map_err(|error| match error {
        DeliveryError::NotSent(reason) | DeliveryError::Refused(reason) => reason,
        other => other.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_leave_the_secrets_folder() {
        for bad in [
            "",
            "../etc/passwd",
            "a/b",
            "a\\b",
            "a b",
            "ü",
            &"x".repeat(65),
        ] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        assert!(check_name("ops-slack_2").is_ok());
        assert_eq!(env_name("ops-slack"), "SQLLY_SECRET_OPS_SLACK");
    }

    #[test]
    fn a_server_reads_secrets_from_the_environment_or_a_mounted_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ops"), "https://hooks.example.com/x\r\n").unwrap();
        let from_file = outside_store("ops", None, Some(dir.path())).unwrap();
        assert_eq!(from_file.as_deref(), Some("https://hooks.example.com/x"));
        let from_env = outside_store("ops", Some("env".into()), Some(dir.path())).unwrap();
        assert_eq!(from_env.as_deref(), Some("env"));
        assert_eq!(outside_store("other", None, Some(dir.path())), Ok(None));
    }

    #[test]
    fn a_broken_secret_is_never_quoted_back() {
        for kind in ["slack", "teams", "webhook", "email"] {
            for text in ["{\"url\": T0K3N", "http://T0K3N.example.com/x", "T0K3N"] {
                let error = check(kind, text).unwrap_err();
                assert!(!error.contains("T0K3N"), "{kind}: {error}");
            }
        }
    }

    #[test]
    fn both_kinds_of_slack_secret_are_understood() {
        assert!(matches!(
            slack("https://hooks.slack.com/services/x"),
            Ok(SlackSecret::Webhook(_))
        ));
        assert!(matches!(
            slack(r#"{"token":"xoxb-1","channel":"C1"}"#),
            Ok(SlackSecret::Bot(_))
        ));
    }
}
