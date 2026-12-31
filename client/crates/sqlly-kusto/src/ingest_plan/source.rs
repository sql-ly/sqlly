//! Files in cloud storage, and the credentials in their addresses.
//!
//! A SAS token or key is held apart from the address from the start. It is
//! written only into the text that is sent, as an obfuscated literal
//! (`h'…'`), which the service keeps out of its own logs. Text a person sees
//! or saves has a placeholder in its place.
//!
//! <https://learn.microsoft.com/kusto/api/connection-strings/storage-connection-strings>

use std::fmt;

use crate::text::string_literal;

/// A credential. It has no `Display`, and `Debug` does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value itself, for building a request.
    pub(super) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// Whether text is to be sent or to be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Secrets {
    /// The real credential, for the request itself and nothing else.
    Sent,
    /// A placeholder, for anything shown, copied, opened in a tab or saved.
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthKind {
    /// Readable by anyone.
    Public,
    /// The signed-in user's own rights.
    Impersonate,
    ManagedIdentity,
    /// The query part of a SAS or presigned address.
    Signature,
    AccountKey,
    /// `ACCESS_KEY_ID,SECRET_ACCESS_KEY`
    AwsKeys,
}

impl AuthKind {
    pub const ALL: [Self; 6] = [
        Self::Impersonate,
        Self::Signature,
        Self::ManagedIdentity,
        Self::AccountKey,
        Self::AwsKeys,
        Self::Public,
    ];

    pub fn is_secret(self) -> bool {
        matches!(self, Self::Signature | Self::AccountKey | Self::AwsKeys)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageSource {
    /// The address without any credential.
    address: String,
    auth: AuthKind,
    /// The managed identity's id, or `system`.
    identity: String,
    secret: Option<Secret>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceError {
    /// Not an `https://` or `abfss://` address with a host and a path.
    BadAddress,
    MissingSecret,
    MissingIdentity,
    /// The address already ends in a credential of another kind.
    TwoCredentials,
}

impl StorageSource {
    /// `address` may be pasted with its credential (`?sv=…`, `;key`); it is
    /// moved out of the address whatever `auth` says.
    pub fn new(
        address: &str,
        auth: AuthKind,
        identity: &str,
        secret: &str,
    ) -> Result<Self, SourceError> {
        let address = address.trim();
        let cut = address.find(['?', ';']).unwrap_or(address.len());
        let (plain, suffix) = address.split_at(cut);
        let secret = secret.trim();
        let (auth, identity, secret) = if suffix.len() <= 1 {
            (auth, identity.trim().to_string(), secret.to_string())
        } else {
            if !secret.is_empty() {
                return Err(SourceError::TwoCredentials);
            }
            embedded(suffix, plain)
        };
        let parsed = url::Url::parse(plain).map_err(|_| SourceError::BadAddress)?;
        let schemes = ["https", "abfss"];
        if !schemes.contains(&parsed.scheme())
            || parsed.host_str().is_none_or(str::is_empty)
            || parsed.path().len() < 2
            || parsed.password().is_some()
            || plain
                .chars()
                .any(|c| c.is_control() || c == '"' || c == '\'')
        {
            return Err(SourceError::BadAddress);
        }
        if auth == AuthKind::ManagedIdentity && identity.is_empty() {
            return Err(SourceError::MissingIdentity);
        }
        if auth.is_secret() && secret.is_empty() {
            return Err(SourceError::MissingSecret);
        }
        Ok(Self {
            address: plain.to_string(),
            auth,
            identity: if auth == AuthKind::ManagedIdentity {
                identity
            } else {
                String::new()
            },
            secret: auth
                .is_secret()
                .then(|| Secret::new(secret.trim_start_matches(['?', ';']))),
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn auth(&self) -> AuthKind {
        self.auth
    }

    pub fn has_secret(&self) -> bool {
        self.secret.is_some()
    }

    fn suffix(&self, value: &str) -> String {
        let data_lake = self.address.contains(".dfs.");
        match self.auth {
            AuthKind::Public => String::new(),
            AuthKind::Impersonate => ";impersonate".to_string(),
            AuthKind::ManagedIdentity => format!(";managed_identity={}", self.identity),
            AuthKind::Signature => format!("?{value}"),
            AuthKind::AccountKey if data_lake => format!(";sharedkey={value}"),
            AuthKind::AccountKey => format!(";{value}"),
            AuthKind::AwsKeys => format!(";AwsCredentials={value}"),
        }
    }

    /// The connection string up to where a credential would start.
    pub(super) fn without_secret(&self) -> String {
        format!("{}{}", self.address, self.suffix(""))
    }

    /// The connection string as a KQL literal, obfuscated when it holds a
    /// credential.
    pub fn literal(&self, secrets: Secrets) -> String {
        let value = match (&self.secret, secrets) {
            (None, _) => return string_literal(&format!("{}{}", self.address, self.suffix(""))),
            (Some(secret), Secrets::Sent) => secret.0.as_str(),
            (Some(_), Secrets::Hidden) => match self.auth {
                AuthKind::Signature => "<SAS token>",
                AuthKind::AwsKeys => "<access key id>,<secret access key>",
                _ => "<account key>",
            },
        };
        format!(
            "h{}",
            string_literal(&format!("{}{}", self.address, self.suffix(value)))
        )
    }

    /// `text` without this source's credential, for error messages that
    /// quote the request back.
    pub fn scrub(&self, text: &str) -> String {
        let Some(secret) = &self.secret else {
            return text.to_string();
        };
        let mut out = text.replace(&secret.0, "…");
        // A message may quote only the part that signs.
        for part in secret.0.split(['&', ',']) {
            let value = part.split_once('=').map_or(part, |(_, value)| value);
            if value.len() >= 16 {
                out = out.replace(value, "…");
                // Percent-encoded and decoded forms of the same signature.
                let decoded: String = url::form_urlencoded::parse(format!("v={value}").as_bytes())
                    .map(|(_, v)| v.into_owned())
                    .collect();
                if decoded.len() >= 16 {
                    out = out
                        .replace(&decoded, "…")
                        .replace(&decoded.replace(' ', "+"), "…");
                }
            }
        }
        out
    }
}

/// The credential a pasted address carries.
fn embedded(suffix: &str, address: &str) -> (AuthKind, String, String) {
    let body = &suffix[1..];
    if suffix.starts_with('?') {
        return (AuthKind::Signature, String::new(), body.to_string());
    }
    let lower = body.to_ascii_lowercase();
    if lower == "impersonate" {
        (AuthKind::Impersonate, String::new(), String::new())
    } else if lower.starts_with("managed_identity=") {
        let id = body["managed_identity=".len()..].to_string();
        (AuthKind::ManagedIdentity, id, String::new())
    } else if lower.starts_with("awscredentials=") {
        let keys = body["awscredentials=".len()..].to_string();
        (AuthKind::AwsKeys, String::new(), keys)
    } else if lower.starts_with("sharedkey=") && address.contains(".dfs.") {
        let key = body["sharedkey=".len()..].to_string();
        (AuthKind::AccountKey, String::new(), key)
    } else {
        (AuthKind::AccountKey, String::new(), body.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAS: &str = "sv=2024-11-04&se=2027-01-01&sr=b&sp=r&sig=AbCdEf0123456789%2BxyzXYZ%3D";
    const BLOB: &str = "https://acct.blob.core.windows.net/in/data.csv";

    #[test]
    fn a_pasted_credential_is_sent_obfuscated_and_shown_never() {
        for (address, auth, secret, sent) in [
            (
                format!("{BLOB}?{SAS}"),
                AuthKind::Impersonate,
                "",
                format!("h'{BLOB}?{SAS}'"),
            ),
            (
                BLOB.to_string(),
                AuthKind::Signature,
                SAS,
                format!("h'{BLOB}?{SAS}'"),
            ),
            (
                format!("{BLOB};c2VjcmV0c2VjcmV0c2VjcmV0=="),
                AuthKind::Public,
                "",
                format!("h'{BLOB};c2VjcmV0c2VjcmV0c2VjcmV0=='"),
            ),
            (
                "abfss://fs@acct.dfs.core.windows.net/a.csv".to_string(),
                AuthKind::AccountKey,
                "c2VjcmV0c2VjcmV0c2VjcmV0==",
                "h'abfss://fs@acct.dfs.core.windows.net/a.csv;sharedkey=c2VjcmV0c2VjcmV0c2VjcmV0=='"
                    .to_string(),
            ),
            (
                "https://b.s3.us-east-1.amazonaws.com/a.csv;AwsCredentials=AKIAEXAMPLE,wJalrXUtnFEMIK7MDENG"
                    .to_string(),
                AuthKind::Public,
                "",
                "h'https://b.s3.us-east-1.amazonaws.com/a.csv;AwsCredentials=AKIAEXAMPLE,wJalrXUtnFEMIK7MDENG'"
                    .to_string(),
            ),
        ] {
            let source = StorageSource::new(&address, auth, "", secret).unwrap();
            assert_eq!(source.literal(Secrets::Sent), sent);
            for shown in [
                source.literal(Secrets::Hidden),
                format!("{source:?}"),
                source.address().to_string(),
                source.scrub(&format!("cannot read {sent}")),
            ] {
                for part in ["AbCdEf", "c2Vjcm", "wJalrX"] {
                    assert!(!shown.contains(part), "{shown}");
                }
            }
        }
    }

    #[test]
    fn a_quoted_signature_is_scrubbed_in_either_spelling() {
        let source = StorageSource::new(BLOB, AuthKind::Signature, "", SAS).unwrap();
        let message =
            "Signature did not match: AbCdEf0123456789+xyzXYZ= / AbCdEf0123456789%2BxyzXYZ%3D";
        assert_eq!(source.scrub(message), "Signature did not match: … / …");
    }

    #[test]
    fn sign_ins_without_a_secret_are_plain_text() {
        let own = StorageSource::new(BLOB, AuthKind::Impersonate, "", "").unwrap();
        assert_eq!(
            own.literal(Secrets::Hidden),
            format!("'{BLOB};impersonate'")
        );
        let identity = StorageSource::new(BLOB, AuthKind::ManagedIdentity, "system", "").unwrap();
        assert_eq!(
            identity.literal(Secrets::Sent),
            format!("'{BLOB};managed_identity=system'")
        );
    }

    #[test]
    fn unusable_addresses_are_refused() {
        let of = |address: &str, auth, secret: &str| StorageSource::new(address, auth, "", secret);
        for bad in [
            "",
            "data.csv",
            "http://acct.blob.core.windows.net/a/b",
            "https://acct.blob.core.windows.net",
            "https://acct.blob.core.windows.net/a'b",
            "https://user:pw@host/a",
        ] {
            assert_eq!(
                of(bad, AuthKind::Public, ""),
                Err(SourceError::BadAddress),
                "{bad}"
            );
        }
        assert_eq!(
            of(BLOB, AuthKind::Signature, ""),
            Err(SourceError::MissingSecret)
        );
        assert_eq!(
            of(BLOB, AuthKind::ManagedIdentity, ""),
            Err(SourceError::MissingIdentity)
        );
        assert_eq!(
            of(&format!("{BLOB}?{SAS}"), AuthKind::AccountKey, "key"),
            Err(SourceError::TwoCredentials)
        );
    }
}
