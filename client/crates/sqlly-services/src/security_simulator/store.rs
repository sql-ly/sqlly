use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::core::{EvidenceCategory, EvidenceCompleteness, SecuritySnapshot};

pub const KEYRING_SERVICE: &str = "SQLLY.security-simulator";
pub const KEYRING_ACCOUNT: &str = "snapshot-key";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedSnapshotManifest {
    pub snapshot_id: String,
    pub connection_id: String,
    pub captured_at_utc: String,
    pub engine_version: String,
    pub content_sha256_hex: String,
    pub hmac_sha256_hex: String,
    pub integrity_note: String,
}

/// Why a snapshot could not be signed, saved, loaded, or listed.
///
/// The UI maps each variant to a catalog message; `Display` is the English
/// form for logs and the CLI. `detail` fields carry the OS or library error,
/// which is technical text and is shown untranslated beside the localized
/// context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotStoreError {
    /// The platform has no per-user data directory to hold snapshots.
    NoDataDirectory,
    CreateDirectory {
        detail: String,
    },
    KeyringUnavailable {
        detail: String,
    },
    KeyringRead {
        detail: String,
    },
    KeyringWrite {
        detail: String,
    },
    /// The credential store holds a value that is not a snapshot key. It is
    /// left untouched: replacing it would make every saved snapshot
    /// unreadable, so only an explicit reset may do that.
    KeyCorrupted,
    Serialize {
        detail: String,
    },
    Encrypt,
    Write {
        detail: String,
    },
    Read {
        snapshot_id: String,
        detail: String,
    },
    Truncated,
    BadMagic,
    UnsupportedVersion {
        version: u16,
    },
    /// Authentication failed: the file was modified or the key changed.
    Decrypt,
    InvalidSnapshot {
        detail: String,
    },
    List {
        detail: String,
    },
}

impl std::fmt::Display for SnapshotStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDataDirectory => write!(f, "No local data directory is available"),
            Self::CreateDirectory { detail } => {
                write!(f, "Failed creating snapshot directory: {detail}")
            }
            Self::KeyringUnavailable { detail } => write!(f, "Keyring unavailable: {detail}"),
            Self::KeyringRead { detail } => write!(f, "Keyring read failed: {detail}"),
            Self::KeyringWrite { detail } => write!(f, "Failed storing snapshot key: {detail}"),
            Self::KeyCorrupted => write!(
                f,
                "The stored snapshot key is unreadable; reset it explicitly to continue"
            ),
            Self::Serialize { detail } => write!(f, "Failed serializing snapshot: {detail}"),
            Self::Encrypt => write!(f, "Snapshot encryption failed"),
            Self::Write { detail } => write!(f, "Failed writing encrypted snapshot: {detail}"),
            Self::Read {
                snapshot_id,
                detail,
            } => write!(f, "Failed reading snapshot '{snapshot_id}': {detail}"),
            Self::Truncated => write!(f, "Corrupted snapshot file: truncated header"),
            Self::BadMagic => write!(f, "Corrupted snapshot file: bad magic"),
            Self::UnsupportedVersion { version } => {
                write!(f, "Unsupported snapshot format version {version}")
            }
            Self::Decrypt => write!(
                f,
                "Snapshot decryption or authentication failed (tampered or wrong key)"
            ),
            Self::InvalidSnapshot { detail } => {
                write!(f, "Invalid decrypted snapshot JSON: {detail}")
            }
            Self::List { detail } => write!(f, "Failed listing snapshots: {detail}"),
        }
    }
}

impl std::error::Error for SnapshotStoreError {}

type HmacSha256 = Hmac<Sha256>;

fn new_mac(key: &[u8]) -> HmacSha256 {
    // HMAC accepts keys of any length, so this never fails.
    <HmacSha256 as KeyInit>::new_from_slice(key).expect("HMAC accepts any key length")
}

pub fn hmac_sha256_bytes(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = new_mac(key);
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

fn manifest_payload(snapshot: &SecuritySnapshot, content_sha256_hex: &str) -> String {
    format!(
        "{}|{}|{}|{}",
        snapshot.id, snapshot.connection_id, snapshot.captured_at_utc, content_sha256_hex
    )
}

fn content_hash_hex(snapshot: &SecuritySnapshot) -> Result<String, SnapshotStoreError> {
    let canonical = serde_json::to_vec(snapshot).map_err(|e| SnapshotStoreError::Serialize {
        detail: e.to_string(),
    })?;
    Ok(hex_encode(&Sha256::digest(&canonical)))
}

/// Produces a tamper-evident manifest over serialized snapshot facts.
pub fn sign_snapshot_manifest(
    snapshot: &SecuritySnapshot,
    signing_key: &[u8],
) -> Result<SignedSnapshotManifest, SnapshotStoreError> {
    let content_sha256_hex = content_hash_hex(snapshot)?;
    let payload = manifest_payload(snapshot, &content_sha256_hex);
    let mac = hmac_sha256_bytes(signing_key, payload.as_bytes());
    Ok(SignedSnapshotManifest {
        snapshot_id: snapshot.id.clone(),
        connection_id: snapshot.connection_id.clone(),
        captured_at_utc: snapshot.captured_at_utc.clone(),
        engine_version: snapshot.engine_version.raw.clone(),
        content_sha256_hex,
        hmac_sha256_hex: hex_encode(&mac),
        integrity_note: "Signed manifest provides tamper evidence since capture, not proof of catalog completeness."
            .to_string(),
    })
}

/// Checks the manifest's content hash and MAC against the snapshot. The MAC
/// comparison is constant-time.
pub fn verify_snapshot_manifest(
    snapshot: &SecuritySnapshot,
    manifest: &SignedSnapshotManifest,
    signing_key: &[u8],
) -> bool {
    let Ok(content_sha256_hex) = content_hash_hex(snapshot) else {
        return false;
    };
    if content_sha256_hex != manifest.content_sha256_hex {
        return false;
    }
    let Some(expected_mac) = hex_decode(&manifest.hmac_sha256_hex) else {
        return false;
    };
    let mut mac = new_mac(signing_key);
    mac.update(manifest_payload(snapshot, &content_sha256_hex).as_bytes());
    mac.verify_slice(&expected_mac).is_ok()
}

/// Preserves previously captured category facts when a refresh fails partially, recording explicit warnings.
pub fn preserve_known_facts_on_partial_failure(
    previous: &SecuritySnapshot,
    mut current: SecuritySnapshot,
) -> SecuritySnapshot {
    if previous.connection_id != current.connection_id
        || previous.database_type != current.database_type
    {
        return current;
    }

    if matches!(
        current.completeness.get(&EvidenceCategory::Principals),
        Some(EvidenceCompleteness::Unavailable { .. })
    ) && !previous.principals.is_empty()
    {
        current.principals = previous.principals.clone();
        current.completeness.insert(
            EvidenceCategory::Principals,
            EvidenceCompleteness::Partial {
                reason: "Retained prior principal inventory after current collector read failed."
                    .to_string(),
            },
        );
        current.partial_errors.push(
            "Principals read failed; preserved previous baseline facts and marked category Partial."
                .to_string(),
        );
    }

    if matches!(
        current
            .completeness
            .get(&EvidenceCategory::ObjectPermissions),
        Some(EvidenceCompleteness::Unavailable { .. })
    ) && !previous.grants.is_empty()
    {
        current.grants = previous.grants.clone();
        current.completeness.insert(
            EvidenceCategory::ObjectPermissions,
            EvidenceCompleteness::Partial {
                reason: "Retained prior grants after current permission catalog read failed."
                    .to_string(),
            },
        );
        current.partial_errors.push(
            "Permission catalog read failed; preserved previous grants and marked category Partial."
                .to_string(),
        );
    }

    if matches!(
        current.completeness.get(&EvidenceCategory::RowPolicies),
        Some(EvidenceCompleteness::Unavailable { .. })
    ) && !previous.policies.is_empty()
    {
        current.policies = previous.policies.clone();
        current.completeness.insert(
            EvidenceCategory::RowPolicies,
            EvidenceCompleteness::Partial {
                reason: "Retained prior row policies after current policy read failed.".to_string(),
            },
        );
    }

    current
}

/// Checks whether a snapshot is older than `max_age_secs` or predates a known policy/schema modification timestamp.
pub fn is_snapshot_stale(
    snapshot: &SecuritySnapshot,
    now_utc_iso: &str,
    latest_policy_change_utc: Option<&str>,
) -> bool {
    if let Some(changed) = latest_policy_change_utc
        && changed > snapshot.captured_at_utc.as_str()
    {
        return true;
    }
    if let (Ok(captured), Ok(now)) = (
        chrono::DateTime::parse_from_rfc3339(&snapshot.captured_at_utc),
        chrono::DateTime::parse_from_rfc3339(now_utc_iso),
    ) {
        let elapsed = now.signed_duration_since(captured);
        return elapsed.num_seconds() > 3600;
    }
    false
}

#[cfg(not(target_arch = "wasm32"))]
mod native_store {
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    use chacha20poly1305::{XChaCha20Poly1305, XNonce};

    use super::{
        KEYRING_ACCOUNT, KEYRING_SERVICE, SecuritySnapshot, SignedSnapshotManifest,
        SnapshotStoreError, hex_encode, sign_snapshot_manifest, verify_snapshot_manifest,
    };

    const MAGIC: &[u8; 4] = b"SQSS";
    const VERSION: u16 = 1;
    const NONCE_LEN: usize = 24;

    #[derive(Clone)]
    pub struct SnapshotMasterKey([u8; 32]);

    impl SnapshotMasterKey {
        pub fn generate() -> Self {
            use rand::Rng;
            let mut bytes = [0u8; 32];
            rand::rng().fill_bytes(&mut bytes);
            Self(bytes)
        }

        pub fn from_bytes(bytes: [u8; 32]) -> Self {
            Self(bytes)
        }

        pub fn as_bytes(&self) -> &[u8; 32] {
            &self.0
        }

        fn encode(&self) -> String {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(self.0)
        }

        fn decode(raw: &str) -> Option<Self> {
            use base64::Engine;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(raw.trim())
                .ok()?;
            Some(Self(bytes.try_into().ok()?))
        }
    }

    impl Drop for SnapshotMasterKey {
        fn drop(&mut self) {
            self.0.fill(0);
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub trait SnapshotKeyProvider: Send + Sync {
        /// Returns the stored key, creating one only when none exists. A
        /// stored value that cannot be decoded is an error, never replaced.
        fn load_or_create(&self) -> Result<SnapshotMasterKey, SnapshotStoreError>;

        /// Replaces the stored key with a fresh one. Every snapshot sealed
        /// with the old key becomes unreadable; call only on explicit user
        /// request.
        fn reset(&self) -> Result<SnapshotMasterKey, SnapshotStoreError>;
    }

    pub struct KeyringSnapshotKey {
        service: String,
        account: String,
    }

    impl Default for KeyringSnapshotKey {
        fn default() -> Self {
            Self {
                service: KEYRING_SERVICE.to_string(),
                account: KEYRING_ACCOUNT.to_string(),
            }
        }
    }

    impl KeyringSnapshotKey {
        fn entry(&self) -> Result<keyring::Entry, SnapshotStoreError> {
            keyring::Entry::new(&self.service, &self.account).map_err(|e| {
                SnapshotStoreError::KeyringUnavailable {
                    detail: e.to_string(),
                }
            })
        }

        fn store_fresh(entry: &keyring::Entry) -> Result<SnapshotMasterKey, SnapshotStoreError> {
            let fresh = SnapshotMasterKey::generate();
            entry
                .set_password(&fresh.encode())
                .map_err(|e| SnapshotStoreError::KeyringWrite {
                    detail: e.to_string(),
                })?;
            Ok(fresh)
        }
    }

    impl SnapshotKeyProvider for KeyringSnapshotKey {
        fn load_or_create(&self) -> Result<SnapshotMasterKey, SnapshotStoreError> {
            let entry = self.entry()?;
            match entry.get_password() {
                Ok(val) => SnapshotMasterKey::decode(&val).ok_or(SnapshotStoreError::KeyCorrupted),
                Err(keyring::Error::NoEntry) => Self::store_fresh(&entry),
                Err(e) => Err(SnapshotStoreError::KeyringRead {
                    detail: e.to_string(),
                }),
            }
        }

        fn reset(&self) -> Result<SnapshotMasterKey, SnapshotStoreError> {
            Self::store_fresh(&self.entry()?)
        }
    }

    /// In-memory key provider for tests. `with_raw` simulates a credential
    /// store holding an undecodable value.
    #[derive(Default)]
    pub struct MemorySnapshotKey(Mutex<MemoryKeySlot>);

    #[derive(Default)]
    enum MemoryKeySlot {
        #[default]
        Empty,
        Key(SnapshotMasterKey),
        Corrupted,
    }

    impl MemorySnapshotKey {
        pub fn with_key(key: SnapshotMasterKey) -> Self {
            Self(Mutex::new(MemoryKeySlot::Key(key)))
        }

        pub fn corrupted() -> Self {
            Self(Mutex::new(MemoryKeySlot::Corrupted))
        }
    }

    impl SnapshotKeyProvider for MemorySnapshotKey {
        fn load_or_create(&self) -> Result<SnapshotMasterKey, SnapshotStoreError> {
            let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                MemoryKeySlot::Key(key) => Ok(key.clone()),
                MemoryKeySlot::Corrupted => Err(SnapshotStoreError::KeyCorrupted),
                MemoryKeySlot::Empty => {
                    let key = SnapshotMasterKey::generate();
                    *guard = MemoryKeySlot::Key(key.clone());
                    Ok(key)
                }
            }
        }

        fn reset(&self) -> Result<SnapshotMasterKey, SnapshotStoreError> {
            let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let key = SnapshotMasterKey::generate();
            *guard = MemoryKeySlot::Key(key.clone());
            Ok(key)
        }
    }

    /// Writes `bytes` to `final_path` so a crash never leaves a half-written
    /// file: a uniquely named temp file in the same directory is written,
    /// flushed to disk, then renamed over the target (atomic on one volume).
    /// On Unix the file is created owner-only (0600).
    fn write_atomic(final_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let dir = final_path
            .parent()
            .ok_or_else(|| std::io::Error::other("snapshot path has no parent directory"))?;
        let name = final_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut suffix = [0u8; 8];
        {
            use rand::Rng;
            rand::rng().fill_bytes(&mut suffix);
        }
        let tmp_path = dir.join(format!(".{name}.{}.tmp", hex_encode(&suffix)));

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let written = (|| {
            let mut file = options.open(&tmp_path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, final_path)
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        #[cfg(unix)]
        if let Ok(dir_handle) = std::fs::File::open(dir) {
            // Persist the rename itself; best effort, the data is already synced.
            let _ = dir_handle.sync_all();
        }
        Ok(())
    }

    /// Creates the snapshot directory (owner-only on Unix). Parents are made
    /// with default permissions so shared app-data folders are untouched.
    fn create_private_dir(root: &Path) -> std::io::Result<()> {
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if root.is_dir() {
            return Ok(());
        }
        // Only Unix sets a mode on the builder.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(root) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && root.is_dir() => Ok(()),
            other => other,
        }
    }

    /// Encrypted-at-rest local security snapshot store using XChaCha20-Poly1305.
    #[derive(Clone)]
    pub struct EncryptedSnapshotStore {
        root: PathBuf,
        key_provider: Arc<dyn SnapshotKeyProvider>,
    }

    impl EncryptedSnapshotStore {
        pub fn new(root: impl Into<PathBuf>, key_provider: Arc<dyn SnapshotKeyProvider>) -> Self {
            Self {
                root: root.into(),
                key_provider,
            }
        }

        pub fn default_user_store() -> Option<Self> {
            let data_dir = dirs::data_local_dir()?;
            Some(Self::new(
                data_dir.join("sqlly").join("security-snapshots"),
                Arc::new(KeyringSnapshotKey::default()),
            ))
        }

        pub fn root(&self) -> &Path {
            &self.root
        }

        /// Replaces the snapshot key after the user confirmed that existing
        /// snapshots will no longer open.
        pub fn reset_key(&self) -> Result<(), SnapshotStoreError> {
            self.key_provider.reset().map(drop)
        }

        fn safe_file_stem(snapshot_id: &str) -> String {
            snapshot_id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        }

        pub fn save(
            &self,
            snapshot: &SecuritySnapshot,
        ) -> Result<(PathBuf, SignedSnapshotManifest), SnapshotStoreError> {
            create_private_dir(&self.root).map_err(|e| SnapshotStoreError::CreateDirectory {
                detail: e.to_string(),
            })?;
            let key = self.key_provider.load_or_create()?;
            let manifest = sign_snapshot_manifest(snapshot, key.as_bytes())?;
            let plaintext =
                serde_json::to_vec(snapshot).map_err(|e| SnapshotStoreError::Serialize {
                    detail: e.to_string(),
                })?;

            let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
            let mut nonce_bytes = [0u8; NONCE_LEN];
            {
                use rand::Rng;
                rand::rng().fill_bytes(&mut nonce_bytes);
            }
            let stem = Self::safe_file_stem(&snapshot.id);
            let mut header = Vec::with_capacity(4 + 2 + NONCE_LEN);
            header.extend_from_slice(MAGIC);
            header.extend_from_slice(&VERSION.to_le_bytes());
            header.extend_from_slice(&nonce_bytes);

            let mut aad = header.clone();
            aad.extend_from_slice(stem.as_bytes());

            let ciphertext = cipher
                .encrypt(
                    &XNonce::from(nonce_bytes),
                    Payload {
                        msg: &plaintext,
                        aad: &aad,
                    },
                )
                .map_err(|_| SnapshotStoreError::Encrypt)?;

            let mut blob = header;
            blob.extend_from_slice(&ciphertext);

            let snap_path = self.root.join(format!("{stem}.secsnap"));
            write_atomic(&snap_path, &blob).map_err(|e| SnapshotStoreError::Write {
                detail: e.to_string(),
            })?;

            let manifest_path = self.root.join(format!("{stem}.manifest.json"));
            let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|e| {
                SnapshotStoreError::Serialize {
                    detail: e.to_string(),
                }
            })?;
            write_atomic(&manifest_path, &manifest_json).map_err(|e| {
                SnapshotStoreError::Write {
                    detail: e.to_string(),
                }
            })?;

            Ok((snap_path, manifest))
        }

        pub fn load(&self, snapshot_id: &str) -> Result<SecuritySnapshot, SnapshotStoreError> {
            let stem = Self::safe_file_stem(snapshot_id);
            let snap_path = self.root.join(format!("{stem}.secsnap"));
            let blob = std::fs::read(&snap_path).map_err(|e| SnapshotStoreError::Read {
                snapshot_id: snapshot_id.to_string(),
                detail: e.to_string(),
            })?;
            if blob.len() < 4 + 2 + NONCE_LEN {
                return Err(SnapshotStoreError::Truncated);
            }
            if &blob[..4] != MAGIC {
                return Err(SnapshotStoreError::BadMagic);
            }
            let version = u16::from_le_bytes([blob[4], blob[5]]);
            if version != VERSION {
                return Err(SnapshotStoreError::UnsupportedVersion { version });
            }
            let header = &blob[..4 + 2 + NONCE_LEN];
            let nonce_bytes = &blob[6..6 + NONCE_LEN];
            let ciphertext = &blob[6 + NONCE_LEN..];

            let key = self.key_provider.load_or_create()?;
            let cipher = XChaCha20Poly1305::new(key.as_bytes().into());
            let mut aad = header.to_vec();
            aad.extend_from_slice(stem.as_bytes());

            let nonce_arr: [u8; NONCE_LEN] = nonce_bytes
                .try_into()
                .map_err(|_| SnapshotStoreError::Truncated)?;
            let plaintext = cipher
                .decrypt(
                    &XNonce::from(nonce_arr),
                    Payload {
                        msg: ciphertext,
                        aad: &aad,
                    },
                )
                .map_err(|_| SnapshotStoreError::Decrypt)?;

            serde_json::from_slice(&plaintext).map_err(|e| SnapshotStoreError::InvalidSnapshot {
                detail: e.to_string(),
            })
        }

        /// Loads a snapshot and checks it against its signed manifest. The
        /// flag is false when the manifest is missing or does not match, i.e.
        /// the file changed after it was saved (tamper evidence, not proof of
        /// completeness).
        pub fn load_verified(
            &self,
            snapshot_id: &str,
        ) -> Result<(SecuritySnapshot, bool), SnapshotStoreError> {
            let snapshot = self.load(snapshot_id)?;
            let stem = Self::safe_file_stem(snapshot_id);
            let manifest = std::fs::read(self.root.join(format!("{stem}.manifest.json")))
                .ok()
                .and_then(|raw| serde_json::from_slice::<SignedSnapshotManifest>(&raw).ok());
            let verified = match manifest {
                Some(m) => {
                    let key = self.key_provider.load_or_create()?;
                    m.snapshot_id == snapshot.id
                        && verify_snapshot_manifest(&snapshot, &m, key.as_bytes())
                }
                None => false,
            };
            Ok((snapshot, verified))
        }

        /// The signed manifests of every saved snapshot, newest capture first.
        /// Reading them needs no key, so listing never touches the keyring.
        pub fn list_manifests(&self) -> Result<Vec<SignedSnapshotManifest>, SnapshotStoreError> {
            let mut out: Vec<SignedSnapshotManifest> = self
                .list_ids()?
                .into_iter()
                .filter_map(|stem| {
                    let raw =
                        std::fs::read(self.root.join(format!("{stem}.manifest.json"))).ok()?;
                    serde_json::from_slice(&raw).ok()
                })
                .collect();
            out.sort_by(|a, b| b.captured_at_utc.cmp(&a.captured_at_utc));
            Ok(out)
        }

        pub fn list_ids(&self) -> Result<Vec<String>, SnapshotStoreError> {
            if !self.root.exists() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            let entries = std::fs::read_dir(&self.root).map_err(|e| SnapshotStoreError::List {
                detail: e.to_string(),
            })?;
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                if let Some(stem) = name.strip_suffix(".secsnap") {
                    out.push(stem.to_string());
                }
            }
            out.sort();
            Ok(out)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::security_simulator::demo_postgres_snapshot;

        fn store_with(provider: MemorySnapshotKey) -> (tempfile::TempDir, EncryptedSnapshotStore) {
            let dir = tempfile::tempdir().expect("tempdir");
            let store =
                EncryptedSnapshotStore::new(dir.path().join("snapshots"), Arc::new(provider));
            (dir, store)
        }

        #[test]
        fn corrupted_key_is_an_error_and_is_never_overwritten() {
            let (_dir, store) = store_with(MemorySnapshotKey::corrupted());
            let snap = demo_postgres_snapshot();
            assert_eq!(
                store.save(&snap).expect_err("corrupted key must not save"),
                SnapshotStoreError::KeyCorrupted
            );
            // Still corrupted: nothing silently replaced the key.
            assert_eq!(
                store.save(&snap).expect_err("still corrupted"),
                SnapshotStoreError::KeyCorrupted
            );
            store.reset_key().expect("explicit reset");
            store.save(&snap).expect("save after reset");
        }

        #[test]
        fn reset_key_makes_older_snapshots_fail_authentication() {
            let (_dir, store) = store_with(MemorySnapshotKey::default());
            let snap = demo_postgres_snapshot();
            store.save(&snap).expect("save");
            store.load(&snap.id).expect("load with same key");
            store.reset_key().expect("reset");
            assert_eq!(
                store.load(&snap.id).expect_err("old key gone"),
                SnapshotStoreError::Decrypt
            );
        }

        #[test]
        fn save_leaves_no_temp_files_and_overwrites_in_place() {
            let (_dir, store) = store_with(MemorySnapshotKey::default());
            let snap = demo_postgres_snapshot();
            store.save(&snap).expect("first save");
            store.save(&snap).expect("second save replaces");
            let names: Vec<String> = std::fs::read_dir(store.root())
                .expect("read dir")
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names.iter().all(|n| !n.ends_with(".tmp")),
                "temp files left behind: {names:?}"
            );
            assert_eq!(names.len(), 2, "one snapshot + one manifest: {names:?}");
            assert_eq!(
                store.list_ids().expect("list"),
                vec![EncryptedSnapshotStore::safe_file_stem(&snap.id)]
            );
        }

        #[test]
        fn saved_snapshots_list_newest_first_and_verify_on_load() {
            let (_dir, store) = store_with(MemorySnapshotKey::default());
            let mut older = demo_postgres_snapshot();
            older.id = "pg-older".into();
            older.captured_at_utc = "2026-11-01T10:00:00+00:00".into();
            let mut newer = older.clone();
            newer.id = "pg-newer".into();
            newer.captured_at_utc = "2026-12-01T10:00:00+00:00".into();
            store.save(&older).expect("save older");
            store.save(&newer).expect("save newer");
            let ids: Vec<String> = store
                .list_manifests()
                .expect("list")
                .into_iter()
                .map(|m| m.snapshot_id)
                .collect();
            assert_eq!(ids, vec!["pg-newer".to_string(), "pg-older".to_string()]);

            let (loaded, verified) = store.load_verified("pg-older").expect("load");
            assert_eq!(loaded, older);
            assert!(verified);

            // A manifest that no longer matches the sealed content does not verify.
            let manifest_path = store.root().join("pg-older.manifest.json");
            let mut m: SignedSnapshotManifest =
                serde_json::from_slice(&std::fs::read(&manifest_path).expect("read"))
                    .expect("parse");
            m.content_sha256_hex = "00".repeat(32);
            std::fs::write(&manifest_path, serde_json::to_vec(&m).expect("json")).expect("write");
            assert!(!store.load_verified("pg-older").expect("load").1);
        }

        #[cfg(unix)]
        #[test]
        fn snapshot_files_and_directory_are_owner_only() {
            use std::os::unix::fs::PermissionsExt;
            let (_dir, store) = store_with(MemorySnapshotKey::default());
            let snap = demo_postgres_snapshot();
            let (path, _) = store.save(&snap).expect("save");
            let file_mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600);
            let dir_mode = std::fs::metadata(store.root())
                .expect("dir meta")
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
        }

        #[test]
        fn tampered_and_truncated_files_report_typed_errors() {
            let (_dir, store) = store_with(MemorySnapshotKey::default());
            let snap = demo_postgres_snapshot();
            let (path, _) = store.save(&snap).expect("save");
            let mut bytes = std::fs::read(&path).expect("read");
            let last = bytes.len() - 1;
            bytes[last] ^= 0xff;
            std::fs::write(&path, &bytes).expect("tamper");
            assert_eq!(
                store.load(&snap.id).expect_err("tampered"),
                SnapshotStoreError::Decrypt
            );
            std::fs::write(&path, b"SQ").expect("truncate");
            assert_eq!(
                store.load(&snap.id).expect_err("truncated"),
                SnapshotStoreError::Truncated
            );
            assert!(matches!(
                store.load("missing").expect_err("missing"),
                SnapshotStoreError::Read { .. }
            ));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native_store::{
    EncryptedSnapshotStore, KeyringSnapshotKey, MemorySnapshotKey, SnapshotKeyProvider,
    SnapshotMasterKey,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_simulator::demo_postgres_snapshot;

    #[test]
    fn hmac_matches_rfc_4231_test_case_2() {
        let mac = hmac_sha256_bytes(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn manifest_verifies_and_detects_tampering() {
        let snap = demo_postgres_snapshot();
        let key = [7u8; 32];
        let manifest = sign_snapshot_manifest(&snap, &key).expect("sign");
        assert!(verify_snapshot_manifest(&snap, &manifest, &key));
        assert!(!verify_snapshot_manifest(&snap, &manifest, &[8u8; 32]));

        let mut bad_mac = manifest.clone();
        bad_mac.hmac_sha256_hex.replace_range(0..2, "00");
        assert!(!verify_snapshot_manifest(&snap, &bad_mac, &key));

        let mut not_hex = manifest.clone();
        not_hex.hmac_sha256_hex = "zz".to_string();
        assert!(!verify_snapshot_manifest(&snap, &not_hex, &key));

        let mut changed = snap.clone();
        changed.collector_identity.push('!');
        assert!(!verify_snapshot_manifest(&changed, &manifest, &key));
    }
}
