//! Who signs, and whose approval counts.
//!
//! Each person has one P-256 key. The private half stays in the operating
//! system's credential store. The public half is shared by hand; adding a
//! colleague's key to the trusted list is what makes their approval count.

use std::path::Path;

use base64::Engine;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature as EcdsaSignature, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::request::Signature;
use super::{ChangeResult, refuse, storage};

const SERVICE: &str = "SQLLY.change-requests";
const SIGNING_ACCOUNT: &str = "signing-key";
const RECORDS_ACCOUNT: &str = "records-key";

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Where the two private keys live.
pub trait ChangeSecrets: Send + Sync {
    /// The stored 32 bytes, or `None` when nothing is stored yet.
    fn load(&self, account: &str) -> ChangeResult<Option<[u8; 32]>>;
    fn save(&self, account: &str, key: &[u8; 32]) -> ChangeResult<()>;
}

/// The operating system's credential store.
pub struct KeyringSecrets;

/// Debug builds can keep several identities apart, to try an approval on one
/// computer. Release builds have exactly one.
fn service() -> String {
    match std::env::var("SQLLY_CHANGE_TEST_IDENTITY") {
        Ok(name) if cfg!(debug_assertions) && !name.is_empty() => format!("{SERVICE}.{name}"),
        _ => SERVICE.to_string(),
    }
}

fn keyring_error(error: impl std::fmt::Display) -> super::ChangeError {
    let detail = error.to_string();
    refuse(
        "services.data_change.errors.keyring",
        format!("SQLLY needs this computer's credential store for change requests: {detail}"),
    )
    .with_arg("detail", detail)
}

impl ChangeSecrets for KeyringSecrets {
    fn load(&self, account: &str) -> ChangeResult<Option<[u8; 32]>> {
        let entry = keyring::Entry::new(&service(), account).map_err(keyring_error)?;
        match entry.get_password() {
            // A damaged entry is an error, never a reason to make a new key:
            // that would orphan every signature and undo record.
            Ok(text) => BASE64
                .decode(text.trim())
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .map(Some)
                .ok_or_else(|| keyring_error("the stored key is damaged")),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(keyring_error(error)),
        }
    }

    fn save(&self, account: &str, key: &[u8; 32]) -> ChangeResult<()> {
        keyring::Entry::new(&service(), account)
            .and_then(|entry| entry.set_password(&BASE64.encode(key)))
            .map_err(keyring_error)
    }
}

/// For tests.
#[derive(Default)]
pub struct MemorySecrets(std::sync::Mutex<std::collections::HashMap<String, [u8; 32]>>);

impl ChangeSecrets for MemorySecrets {
    fn load(&self, account: &str) -> ChangeResult<Option<[u8; 32]>> {
        Ok(self.0.lock().map_err(storage)?.get(account).copied())
    }

    fn save(&self, account: &str, key: &[u8; 32]) -> ChangeResult<()> {
        self.0.lock().map_err(storage)?.insert(account.into(), *key);
        Ok(())
    }
}

/// The key that encrypts recorded values, created on first use.
pub(super) fn records_key(secrets: &dyn ChangeSecrets) -> ChangeResult<[u8; 32]> {
    if let Some(key) = secrets.load(RECORDS_ACCOUNT)? {
        return Ok(key);
    }
    let key: [u8; 32] = rand::random();
    secrets.save(RECORDS_ACCOUNT, &key)?;
    Ok(key)
}

#[derive(Clone)]
pub struct Identity {
    pub name: String,
    key: SigningKey,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("name", &self.name)
            .finish()
    }
}

impl Identity {
    /// The identity on this computer, or `None` before one was created.
    pub fn load(secrets: &dyn ChangeSecrets, name: &str) -> ChangeResult<Option<Self>> {
        let Some(bytes) = secrets.load(SIGNING_ACCOUNT)? else {
            return Ok(None);
        };
        let key = SigningKey::from_bytes(&bytes.into())
            .map_err(|_| keyring_error("the stored key is damaged"))?;
        Ok(Some(Identity {
            name: name.trim().to_string(),
            key,
        }))
    }

    pub fn check_name(name: &str) -> ChangeResult<()> {
        if name.trim().is_empty() {
            return Err(refuse(
                "services.data_change.errors.no_name",
                "Enter your name first, so others can see who asked and who approved",
            ));
        }
        Ok(())
    }

    /// Loads the identity, creating its key the first time.
    pub fn load_or_create(secrets: &dyn ChangeSecrets, name: &str) -> ChangeResult<Self> {
        Self::check_name(name)?;
        if let Some(found) = Self::load(secrets, name)? {
            return Ok(found);
        }
        loop {
            let bytes: [u8; 32] = rand::random();
            // Almost every 32 bytes are a valid scalar; retry the rest.
            if SigningKey::from_bytes(&bytes.into()).is_ok() {
                secrets.save(SIGNING_ACCOUNT, &bytes)?;
                break;
            }
        }
        Self::load(secrets, name)?.ok_or_else(|| keyring_error("the new key was not kept"))
    }

    pub fn public_key(&self) -> String {
        BASE64.encode(self.key.verifying_key().to_sec1_point(true).as_bytes())
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public_key())
    }

    pub(super) fn sign(&self, digest: &[u8; 32]) -> Signature {
        let signature: EcdsaSignature = self.key.sign(digest);
        Signature {
            key: self.public_key(),
            signature: BASE64.encode(signature.to_bytes()),
        }
    }
}

fn verifying_key(key: &str) -> Option<VerifyingKey> {
    let bytes = BASE64.decode(key).ok()?;
    // One spelling per key: compressed, canonical base64.
    (bytes.len() == 33 && BASE64.encode(&bytes) == key)
        .then(|| VerifyingKey::from_sec1_bytes(&bytes).ok())
        .flatten()
}

pub(super) fn verify_signature(signed: &Signature, digest: &[u8; 32]) -> bool {
    let signature = BASE64
        .decode(&signed.signature)
        .ok()
        .and_then(|bytes| EcdsaSignature::from_slice(&bytes).ok());
    match (verifying_key(&signed.key), signature) {
        (Some(key), Some(signature)) => key.verify(digest, &signature).is_ok(),
        _ => false,
    }
}

/// Short form two people can read to each other: eight groups of four.
pub fn fingerprint(public_key: &str) -> String {
    let digest = super::catalog::hex::encode_lower(&Sha256::digest(public_key.as_bytes()));
    digest.as_bytes()[..32]
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Person {
    pub name: String,
    pub key: String,
}

/// People whose signature counts on this computer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct People {
    pub people: Vec<Person>,
}

impl People {
    pub fn read(path: &Path) -> ChangeResult<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map_err(storage),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(storage(error)),
        }
    }

    pub fn write(&self, path: &Path) -> ChangeResult<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(storage)?;
        super::store::write_private(path, &bytes)
    }

    pub fn name_of(&self, key: &str) -> Option<&str> {
        self.people
            .iter()
            .find(|p| p.key == key)
            .map(|p| p.name.as_str())
    }

    /// Adds a colleague from the text they shared: their key alone.
    pub fn add(&mut self, name: &str, key: &str) -> ChangeResult<()> {
        let (name, key) = (name.trim(), key.trim());
        if name.is_empty() {
            return Err(refuse(
                "services.data_change.errors.person_name",
                "Enter the person's name",
            ));
        }
        if verifying_key(key).is_none() {
            return Err(refuse(
                "services.data_change.errors.person_key",
                "That is not a SQLLY signing key. Ask your colleague to copy it from Data Change > People",
            ));
        }
        if let Some(known) = self.name_of(key) {
            let known = known.to_string();
            return Err(refuse(
                "services.data_change.errors.person_known",
                format!("That key is already in the list, as {known}"),
            )
            .with_arg("name", known));
        }
        self.people.push(Person {
            name: name.into(),
            key: key.into(),
        });
        Ok(())
    }

    pub fn remove(&mut self, key: &str) -> bool {
        let before = self.people.len();
        self.people.retain(|p| p.key != key);
        before != self.people.len()
    }
}
