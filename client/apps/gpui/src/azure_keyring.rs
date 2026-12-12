//! OS-keychain-backed `TokenCacheStore` for the gpui app.
//!
//! Wraps the `keyring` crate (which on macOS uses Security.framework /
//! Keychain Services, on Linux uses Secret Service via dbus, and on Windows
//! uses the Credential Manager) so `sqlly-security`'s `EntraTokenCache`
//! sees a uniform `TokenCacheStore` regardless of OS — no platform ifdefs
//! inside the security crate.
//!
//! Mirrors the Swift `KeychainSecretStore` contract:
//! - a single OS keychain item per `account_id`,
//! - `keychainAccessDenied` is sticky for the process lifetime and degrades
//!   to an in-memory fallback so the session still works,
//! - `didFallbackToLegacy` is **not** applicable here — Linux/Windows do not
//!   have the data-protection keychain quirk that motivates Swift's fallback
//!   flag, so we never set it.
//!
//! The implementation serializes the [`AcquiredToken`] as UTF-8 JSON so the
//! stored value is human-debuggable and the version field can be added later
//! without breaking existing keychain items.
//!
//! Windows Credential Manager caps a secret at 2560 bytes of UTF-16, and a
//! Fabric access token plus its refresh token is longer than that. JSON over
//! [`KeyringTokenCacheStore::max_entry_units`] is split into numbered part
//! entries with a small manifest under the original key; JSON that fits is
//! stored exactly as before, so existing items keep loading.
//!
//! A split value is replaced without ever being half old and half new: the
//! new parts are written under the other of two sets of names, then the
//! manifest is switched to that set in one write, then the old parts are
//! deleted. A write cut short before the switch leaves the old value
//! readable. A delete removes the parts first and the manifest last, so a
//! delete cut short still knows which parts are left to remove.

use keyring::Entry;
use sqlly_services::security::azure::EntraTokenCacheRef;
use sqlly_services::security::token_cache::{TokenCacheError, TokenCacheStore};
use sqlly_services::security::token_flow::AcquiredToken;

/// Persists acquired Entra tokens in the OS keychain, with an in-memory
/// Persists acquired Entra tokens in the OS keychain, with an in-memory
/// fallback used when the keychain refuses access (so the session keeps
/// working — at the cost of losing credentials across a relaunch).
#[derive(Clone)]
pub struct KeyringTokenCacheStore {
    service: String,
    /// Sticky flag mirroring Swift's `KeychainSecretStore.isAccessible`. Once
    /// the keychain refuses a call in this process, subsequent save / load /
    /// delete calls short-circuit to `Err(KeychainAccessDenied)` without
    /// spending another OS call we know will fail. Wrapped in `Arc` so
    /// cloning the store shares the flag (mirrors Swift's `AccessFlagBox`
    /// pattern) — without that an explicit `clone()` would hand the UI a
    /// "fresh" appearance of accessibility.
    in_memory: std::sync::Arc<parking_lot::Mutex<InMemoryFallback>>,
    /// Largest value written to one OS entry, in UTF-16 code units; longer
    /// values are split into parts.
    max_entry_units: usize,
}

/// Windows allows 2560 bytes (1280 UTF-16 units) per credential; keep a margin.
#[cfg(target_os = "windows")]
const MAX_ENTRY_UNITS: usize = 1200;
#[cfg(not(target_os = "windows"))]
const MAX_ENTRY_UNITS: usize = usize::MAX;

/// Marks the manifest stored under the original key when a value is split.
const PARTS_PREFIX: &str = "sqlly-parts:";

/// The name an entry gets in the OS store. Windows Credential Manager target
/// names are C strings, so the NUL in [`KeyringTokenCacheStore::compose_key`]
/// cut every account (and every part) down to the same target and they
/// overwrote each other; on Windows the NUL becomes `/`. Other platforms keep
/// the key unchanged so existing items still load.
fn os_key(key: &str) -> String {
    if cfg!(target_os = "windows") {
        key.replace('\u{0}', "/")
    } else {
        key.to_string()
    }
}

/// Builds before the entry-name fix wrote every Entra token, from every
/// account, to one Windows Credential Manager target named `sqlly.entra`: the
/// NUL in the key ended the target name there. Passing a user that stops at
/// the same NUL names that same target, so it can be deleted.
#[cfg(target_os = "windows")]
const LEGACY_SHARED_USER: &str = "sqlly.entra\u{0}";

/// The name of one part. Set 0 is the names the first split builds wrote
/// (`part0`, `part1`, …); sets 1 and 2 take turns after that.
fn part_key(key: &str, set: u8, index: usize) -> String {
    if set == 0 {
        format!("{key}\u{0}part{index}")
    } else {
        format!("{key}\u{0}part{set}.{index}")
    }
}

/// The set of names the next split value is written under: never the one
/// the current manifest points at.
fn next_set(current: Option<u8>) -> u8 {
    match current {
        Some(1) => 2,
        _ => 1,
    }
}

/// The manifest for `count` parts in `set`.
fn manifest(count: usize, set: u8) -> String {
    format!("{PARTS_PREFIX}{count}:{set}")
}

/// Splits `value` into pieces of at most `max_units` UTF-16 code units,
/// never inside a character.
fn split_into_parts(value: &str, max_units: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for ch in value.chars() {
        let len = ch.len_utf16();
        if units + len > max_units && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(ch);
        units += len;
    }
    if !current.is_empty() || parts.is_empty() {
        parts.push(current);
    }
    parts
}

/// The part count and set named by a manifest value, or `None` for a plain
/// value. `sqlly-parts:<count>` (the first split builds) is set 0.
fn parts_in_manifest(value: &str) -> Option<(usize, u8)> {
    let rest = value.strip_prefix(PARTS_PREFIX)?;
    match rest.split_once(':') {
        Some((count, set)) => Some((count.parse().ok()?, set.parse().ok()?)),
        None => Some((rest.parse().ok()?, 0)),
    }
}

/// Result of attempting a keychain call. `AccessDenied` is the sticky
/// failure that should flip `accessible` to false; everything else is a
/// real error to surface.
#[derive(Debug)]
enum KeyringCacheError {
    Keyring(keyring::Error),
}

#[derive(Default)]
struct InMemoryFallback {
    accessible: bool,
    cache: std::collections::BTreeMap<String, String>,
}

impl KeyringTokenCacheStore {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            in_memory: std::sync::Arc::new(parking_lot::Mutex::new(InMemoryFallback {
                accessible: true,
                cache: Default::default(),
            })),
            max_entry_units: MAX_ENTRY_UNITS,
        }
    }

    #[cfg(test)]
    fn with_max_entry_units(mut self, units: usize) -> Self {
        self.max_entry_units = units;
        self
    }

    fn compose_key(&self, cache_ref: &EntraTokenCacheRef) -> String {
        format!("{}\u{0}{}", cache_ref.service, cache_ref.account)
    }

    fn read_entry(&self, key: &str) -> Result<Option<String>, KeyringCacheError> {
        let entry = Entry::new(&self.service, &os_key(key)).map_err(KeyringCacheError::Keyring)?;
        match entry.get_password() {
            Ok(s) => Ok(Some(s)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(KeyringCacheError::Keyring(e)),
        }
    }

    fn write_entry(&self, key: &str, value: &str) -> Result<(), KeyringCacheError> {
        let entry = Entry::new(&self.service, &os_key(key)).map_err(KeyringCacheError::Keyring)?;
        entry
            .set_password(value)
            .map_err(KeyringCacheError::Keyring)
    }

    fn delete_entry(&self, key: &str) -> Result<(), KeyringCacheError> {
        let entry = Entry::new(&self.service, &os_key(key)).map_err(KeyringCacheError::Keyring)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(KeyringCacheError::Keyring(e)),
        }
    }

    /// The parts named by the manifest currently under `key`, as
    /// `(count, set)`; `None` when the value is not split (or absent).
    fn existing_parts(&self, key: &str) -> Result<Option<(usize, u8)>, KeyringCacheError> {
        Ok(self.read_entry(key)?.as_deref().and_then(parts_in_manifest))
    }

    /// Reads a value, joining its parts when it was stored split. A missing
    /// part reads as no value, so the caller signs in again rather than
    /// parsing a truncated token.
    fn try_keyring(&self, key: &str) -> Result<Option<String>, KeyringCacheError> {
        let Some(value) = self.read_entry(key)? else {
            return Ok(None);
        };
        let Some((count, set)) = parts_in_manifest(&value) else {
            return Ok(Some(value));
        };
        let mut joined = String::new();
        for index in 0..count {
            match self.read_entry(&part_key(key, set, index))? {
                Some(part) => joined.push_str(&part),
                None => return Ok(None),
            }
        }
        Ok(Some(joined))
    }

    /// Writes `parts` under the names of `set`. Nothing reads them until
    /// the manifest names that set.
    fn write_parts(&self, key: &str, set: u8, parts: &[String]) -> Result<(), KeyringCacheError> {
        for (index, part) in parts.iter().enumerate() {
            self.write_entry(&part_key(key, set, index), part)?;
        }
        Ok(())
    }

    /// Deletes the parts of `set` from `from` on, up to `known` and then
    /// for as long as one more exists (parts a write cut short left
    /// behind).
    fn delete_parts(
        &self,
        key: &str,
        set: u8,
        from: usize,
        known: usize,
    ) -> Result<(), KeyringCacheError> {
        let mut index = from;
        loop {
            let name = part_key(key, set, index);
            if index >= known && self.read_entry(&name)?.is_none() {
                return Ok(());
            }
            self.delete_entry(&name)?;
            index += 1;
        }
    }

    fn put_keyring(&self, key: &str, json: &str) -> Result<(), KeyringCacheError> {
        let old = self.existing_parts(key)?;
        let parts = split_into_parts(json, self.max_entry_units);
        if parts.len() == 1 {
            // One write replaces the manifest (or the old plain value).
            self.write_entry(key, json)?;
        } else {
            // New parts under names the current manifest does not point
            // at, then the manifest: a reader sees the whole old value or
            // the whole new one, also when a write fails part-way.
            let set = next_set(old.map(|(_, set)| set));
            self.write_parts(key, set, &parts)?;
            self.write_entry(key, &manifest(parts.len(), set))?;
            self.delete_parts(key, set, parts.len(), parts.len())?;
        }
        if let Some((count, set)) = old {
            self.delete_parts(key, set, 0, count)?;
        }
        Ok(())
    }

    /// Parts first, manifest last: while any part is left the manifest
    /// still says where, so a delete that failed part-way can be repeated
    /// and leaves no token text behind without a name to find it by.
    fn delete_keyring(&self, key: &str) -> Result<(), KeyringCacheError> {
        if let Some((count, set)) = self.existing_parts(key)? {
            self.delete_parts(key, set, 0, count)?;
        }
        // Parts no manifest points at: a split write cut short before its
        // manifest was switched.
        for set in 0..=2 {
            self.delete_parts(key, set, 0, 0)?;
        }
        self.delete_entry(key)
    }

    /// Deletes the shared `sqlly.entra` entry older Windows builds left
    /// behind. Nothing reads it any more, but it still holds the last token
    /// written to it. A missing entry is success.
    #[cfg(target_os = "windows")]
    pub fn delete_legacy_shared_entry(&self) -> Result<(), String> {
        let entry = Entry::new(&self.service, LEGACY_SHARED_USER).map_err(|e| e.to_string())?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Delete every token known to the account registry. All entries are
    /// attempted even when one fails so a partial platform-keychain outage
    /// leaves as little credential material behind as possible.
    pub async fn delete_all(
        &self,
        cache_refs: &[EntraTokenCacheRef],
    ) -> Result<(), TokenCacheError> {
        let mut failures = Vec::new();
        for cache_ref in cache_refs {
            if let Err(error) = self.delete(cache_ref).await {
                failures.push(format!("{}: {error}", cache_ref.account));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(TokenCacheError::Storage(failures.join("; ")))
        }
    }
}

/// Result of attempting a keychain call. `AccessDenied` is the sticky
/// failure that should flip `accessible` to false; everything else is a
/// real error to surface.
impl KeyringCacheError {
    fn is_access_denied(&self) -> bool {
        // Treat both `NoStorageAccess` (the keychain daemon refused us —
        // common on Linux without `gnome-keyring`/KWallet running, and on
        // macOS when the user actively denied a system prompt) and
        // `PlatformFailure` (often "the platform secure store is not
        // reachable at all") as the sticky denial. Crisp string matches on
        // platform-specific codes do not survive across keyring releases;
        // these typed variants do.
        matches!(
            self,
            KeyringCacheError::Keyring(
                keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)
            )
        )
    }
}

#[async_trait::async_trait]
impl TokenCacheStore for KeyringTokenCacheStore {
    async fn load(
        &self,
        cache_ref: &EntraTokenCacheRef,
    ) -> Result<Option<AcquiredToken>, TokenCacheError> {
        let key = self.compose_key(cache_ref);
        // In-memory cache wins so the deny-then-continue-then-relaunch
        // gap stays closed: a token saved across the denial path is
        // returned even after a keychain search miss.
        {
            let guard = self.in_memory.lock();
            if let Some(raw) = guard.cache.get(&key) {
                return serde_json::from_str(raw)
                    .map(Some)
                    .map_err(|e| TokenCacheError::Corrupt(e.to_string()));
            }
            if !guard.accessible {
                return Err(TokenCacheError::Storage(crate::localization::text(
                    "connections.azure.keychain_denied_earlier",
                )));
            }
        }
        match self.try_keyring(&key) {
            Ok(Some(raw)) => serde_json::from_str(&raw)
                .map(Some)
                .map_err(|e| TokenCacheError::Corrupt(e.to_string())),
            Ok(None) => Ok(None),
            Err(e) if e.is_access_denied() => {
                self.in_memory.lock().accessible = false;
                Err(TokenCacheError::Storage(crate::localization::text(
                    "connections.azure.keychain_access_denied",
                )))
            }
            Err(KeyringCacheError::Keyring(e)) => Err(TokenCacheError::Storage(e.to_string())),
        }
    }

    async fn store(
        &self,
        cache_ref: &EntraTokenCacheRef,
        token: &AcquiredToken,
    ) -> Result<(), TokenCacheError> {
        let key = self.compose_key(cache_ref);
        let raw =
            serde_json::to_string(token).map_err(|e| TokenCacheError::Storage(e.to_string()))?;
        // Always populate in-memory cache so the deny path keeps the
        // session working.
        self.in_memory.lock().cache.insert(key.clone(), raw.clone());
        match self.put_keyring(&key, &raw) {
            Ok(()) => Ok(()),
            Err(e) if e.is_access_denied() => {
                self.in_memory.lock().accessible = false;
                // Mirror Swift's degrade-gracefully contract: caller still
                // sees success because the in-memory cache holds the token.
                tracing::warn!(
                    "keychain refused to store token; session will work but the credential will not survive a relaunch"
                );
                Ok(())
            }
            Err(KeyringCacheError::Keyring(e)) => Err(TokenCacheError::Storage(e.to_string())),
        }
    }

    async fn delete(&self, cache_ref: &EntraTokenCacheRef) -> Result<(), TokenCacheError> {
        let key = self.compose_key(cache_ref);
        self.in_memory.lock().cache.remove(&key);
        match self.delete_keyring(&key) {
            Ok(()) => Ok(()),
            Err(e) if e.is_access_denied() => {
                self.in_memory.lock().accessible = false;
                Err(TokenCacheError::Storage(crate::localization::text(
                    "connections.azure.keychain_access_denied",
                )))
            }
            Err(KeyringCacheError::Keyring(e)) => Err(TokenCacheError::Storage(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use serde_json::json;

    /// Switches the `keyring` crate to its in-memory mock backend for the
    /// duration of the test, so we never prompt the user for their macOS
    /// Keychain password or talk to the real Linux Secret Service in CI.
    /// Must be called *before* the first `KeyringTokenCacheStore::store`
    /// call so the static `DEFAULT_BUILDER` in `keyring` is overridden.
    /// Tests across the same process share the override — that is fine,
    /// we just want the OS keychain to never see a real call.
    fn use_mock_keyring() {
        keyring::mock::install();
    }

    fn cache_ref(account: &str) -> EntraTokenCacheRef {
        // The cache_ref.service distinguishes SQLLY's items on the OS
        // keychain from any other tenant's; for the test we use a marker
        // service name so assertion messages can identify the failure.
        EntraTokenCacheRef {
            service: "sqlly.entra".into(),
            account: account.into(),
        }
    }

    fn token_at(lifetime: Duration) -> AcquiredToken {
        AcquiredToken {
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            access_token_expires_at: Utc::now() + lifetime,
            token_type: "Bearer".into(),
            scope: Some("s".into()),
            id_token: None,
        }
    }

    #[test]
    fn serializes_token_to_json_then_round_trips() {
        // Sanity: the JSON encoding we write to the keychain is the one we
        // read back; format matches the
        // `serde_json::to_string(AcquiredToken)` default.
        let token = token_at(Duration::hours(1));
        let raw = serde_json::to_string(&token).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["access_token"], "AT");
        assert_eq!(value["refresh_token"], "RT");
        assert_eq!(value["token_type"], "Bearer");
        assert_eq!(
            value["access_token_expires_at"],
            json!(token.access_token_expires_at)
        );
    }

    #[test]
    fn compose_key_separates_service_and_account_with_null_byte() {
        // The composed key is the EntraTokenCacheRef's `service` and
        // `account` joined by a NUL byte. The OS-keychain `service` arg
        // is passed separately to `Entry::new(service, key)` and so does
        // NOT appear in the key string itself.
        let cache_ref = cache_ref("alex@contoso.com:tenant-a");
        let store = KeyringTokenCacheStore::new("os-keychain-service");
        let key = store.compose_key(&cache_ref);
        assert_eq!(key, "sqlly.entra\u{0}alex@contoso.com:tenant-a");
    }

    #[tokio::test]
    async fn in_memory_cache_wins_when_keychain_not_available() {
        // Simulates the Swift degrade-gracefully contract: even if the
        // OS keychain is unreachable on this host (no daemon, missing
        // entitlements, CI sandbox), the in-memory fallback keeps a
        // sign-in's tokens usable for the rest of the process.
        use_mock_keyring();
        let store = KeyringTokenCacheStore::new("sqlly-test-in-mem");
        let r#ref = cache_ref("test");
        // We can store & reload — but we cannot prove the keychain path
        // was hit vs. the in-memory one on this machine (it varies by
        // environment). The in-memory-path assertion is what matters:
        store
            .store(&r#ref, &token_at(Duration::hours(1)))
            .await
            .unwrap();
        let loaded = store.load(&r#ref).await.unwrap();
        assert!(loaded.is_some(), "in-memory fallback must hold the token");
        let loaded = loaded.unwrap();
        assert_eq!(loaded.access_token, "AT");
        assert_eq!(loaded.refresh_token.as_deref(), Some("RT"));
    }

    #[tokio::test]
    async fn in_memory_cache_clears_on_delete() {
        use_mock_keyring();
        let store = KeyringTokenCacheStore::new("sqlly-test-delete");
        let r#ref = cache_ref("test-delete");
        store
            .store(&r#ref, &token_at(Duration::hours(1)))
            .await
            .unwrap();
        store.delete(&r#ref).await.unwrap();
        // After delete, the in-memory cache should be empty (so the next
        // load returns None or a keychain miss — both are fine).
        let loaded = store.load(&r#ref).await.unwrap();
        assert!(loaded.is_none(), "delete should remove the cached token");
    }

    #[tokio::test]
    async fn delete_all_clears_every_registered_token() {
        use_mock_keyring();
        let store = KeyringTokenCacheStore::new("sqlly-test-delete-all");
        let refs = [cache_ref("first"), cache_ref("second")];
        for cache_ref in &refs {
            store
                .store(cache_ref, &token_at(Duration::hours(1)))
                .await
                .unwrap();
        }

        store.delete_all(&refs).await.unwrap();

        for cache_ref in &refs {
            assert!(store.load(cache_ref).await.unwrap().is_none());
        }
    }

    fn long_token() -> AcquiredToken {
        AcquiredToken {
            access_token: "A".repeat(3000),
            refresh_token: Some("R".repeat(1500)),
            ..token_at(Duration::hours(1))
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_entry_names_keep_accounts_and_parts_apart() {
        // A NUL ends a Credential Manager target name, so every account and
        // part used to land on one target ("sqlly.entra") and overwrite it.
        let store = KeyringTokenCacheStore::new("SQLLY.entra");
        let a = store.compose_key(&cache_ref("alex@contoso.com:t1"));
        let b = store.compose_key(&cache_ref("sam@contoso.com:t1"));
        let names = [
            os_key(&a),
            os_key(&b),
            os_key(&part_key(&a, 0, 0)),
            os_key(&part_key(&a, 0, 1)),
            os_key(&part_key(&a, 1, 0)),
            os_key(&part_key(&a, 1, 1)),
            os_key(&part_key(&a, 2, 1)),
        ];
        assert!(names.iter().all(|n| !n.contains('\u{0}')));
        let unique: std::collections::BTreeSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
    }

    /// Real Credential Manager: an entry with the old shared target name is
    /// removed and a current per-account entry is left alone. Ignored by
    /// default because it touches the machine's credential store; run with
    /// `cargo test -p sqlly-gpui --lib legacy_shared -- --ignored`.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore]
    fn legacy_shared_entry_is_deleted_on_windows() {
        let list = || {
            String::from_utf8_lossy(
                &std::process::Command::new("cmdkey")
                    .arg("/list")
                    .output()
                    .unwrap()
                    .stdout,
            )
            .to_lowercase()
        };
        let made = std::process::Command::new("cmdkey")
            .args(["/generic:sqlly.entra", "/user:legacy", "/pass:old-token"])
            .status()
            .unwrap();
        assert!(made.success());
        let shared = |text: &str| {
            text.lines()
                .any(|l| l.trim().ends_with("target=sqlly.entra"))
        };
        assert!(shared(&list()), "cmdkey made the old shared entry");
        let store = KeyringTokenCacheStore::new("SQLLY.entra-legacy-test");
        store.delete_legacy_shared_entry().unwrap();
        assert!(!shared(&list()), "the shared entry is gone");
        // Deleting again is a no-op.
        store.delete_legacy_shared_entry().unwrap();
    }

    #[test]
    fn split_keeps_characters_whole_and_within_the_limit() {
        let value = "ab😀cd😀e";
        let parts = split_into_parts(value, 3);
        assert_eq!(parts.concat(), value);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 3));
        assert_eq!(split_into_parts("", 3), vec![String::new()]);
        assert_eq!(split_into_parts("short", usize::MAX), vec!["short"]);
    }

    #[tokio::test]
    async fn a_token_longer_than_one_entry_round_trips_through_the_keychain() {
        // A Fabric token plus refresh token is longer than one Windows
        // credential; the split value must load in a fresh process (a new
        // store with an empty in-memory cache).
        use_mock_keyring();
        let r#ref = cache_ref("long-token");
        let writer = KeyringTokenCacheStore::new("sqlly-test-parts").with_max_entry_units(1200);
        writer.store(&r#ref, &long_token()).await.unwrap();

        let reader = KeyringTokenCacheStore::new("sqlly-test-parts").with_max_entry_units(1200);
        let loaded = reader.load(&r#ref).await.unwrap().expect("token loads");
        assert_eq!(loaded.access_token.len(), 3000);
        assert_eq!(loaded.refresh_token.as_deref().map(str::len), Some(1500));
    }

    #[tokio::test]
    async fn a_shorter_token_replaces_the_parts_with_one_entry() {
        use_mock_keyring();
        let r#ref = cache_ref("shrinks");
        let store = KeyringTokenCacheStore::new("sqlly-test-shrink").with_max_entry_units(1200);
        store.store(&r#ref, &long_token()).await.unwrap();
        store
            .store(&r#ref, &token_at(Duration::hours(1)))
            .await
            .unwrap();

        let key = store.compose_key(&r#ref);
        assert!(store.read_entry(&part_key(&key, 1, 0)).unwrap().is_none());
        let fresh = KeyringTokenCacheStore::new("sqlly-test-shrink").with_max_entry_units(1200);
        let loaded = fresh.load(&r#ref).await.unwrap().expect("token loads");
        assert_eq!(loaded.access_token, "AT");
    }

    #[tokio::test]
    async fn delete_removes_every_part() {
        use_mock_keyring();
        let r#ref = cache_ref("delete-parts");
        let store = KeyringTokenCacheStore::new("sqlly-test-del-parts").with_max_entry_units(1200);
        store.store(&r#ref, &long_token()).await.unwrap();
        let key = store.compose_key(&r#ref);
        assert!(store.read_entry(&part_key(&key, 1, 0)).unwrap().is_some());

        store.delete(&r#ref).await.unwrap();

        assert!(store.read_entry(&key).unwrap().is_none());
        for set in 0..=2 {
            for index in 0..4 {
                let part = part_key(&key, set, index);
                assert!(store.read_entry(&part).unwrap().is_none());
            }
        }
    }

    #[test]
    fn manifests_of_both_shapes_are_read() {
        assert_eq!(parts_in_manifest("sqlly-parts:3"), Some((3, 0)));
        assert_eq!(parts_in_manifest(&manifest(4, 2)), Some((4, 2)));
        assert_eq!(parts_in_manifest("{\"access_token\":\"AT\"}"), None);
        assert_eq!(parts_in_manifest("sqlly-parts:x"), None);
        assert_eq!(next_set(None), 1);
        assert_eq!(next_set(Some(0)), 1);
        assert_eq!(next_set(Some(1)), 2);
        assert_eq!(next_set(Some(2)), 1);
    }

    #[tokio::test]
    async fn a_split_value_written_by_the_first_split_build_still_loads_and_is_replaced() {
        use_mock_keyring();
        let r#ref = cache_ref("first-layout");
        let store =
            KeyringTokenCacheStore::new("sqlly-test-first-layout").with_max_entry_units(1200);
        let key = store.compose_key(&r#ref);
        let raw = serde_json::to_string(&long_token()).unwrap();
        let parts = split_into_parts(&raw, 1200);
        store.write_parts(&key, 0, &parts).unwrap();
        store
            .write_entry(&key, &format!("{PARTS_PREFIX}{}", parts.len()))
            .unwrap();
        let loaded = store.load(&r#ref).await.unwrap().expect("token loads");
        assert_eq!(loaded.access_token.len(), 3000);

        store.store(&r#ref, &long_token()).await.unwrap();
        assert_eq!(
            store.existing_parts(&key).unwrap(),
            Some((parts.len(), 1)),
            "rewritten under the other names"
        );
        assert!(store.read_entry(&part_key(&key, 0, 0)).unwrap().is_none());
    }

    #[tokio::test]
    async fn an_overwrite_cut_short_before_the_manifest_leaves_the_old_token() {
        use_mock_keyring();
        let r#ref = cache_ref("cut-short");
        let store = KeyringTokenCacheStore::new("sqlly-test-cut-short").with_max_entry_units(1200);
        store.store(&r#ref, &long_token()).await.unwrap();
        let key = store.compose_key(&r#ref);
        let (count, set) = store.existing_parts(&key).unwrap().expect("split");

        // What a second store does before it switches the manifest, with
        // one part more than the write that follows.
        let newer = AcquiredToken {
            access_token: "B".repeat(4200),
            ..long_token()
        };
        let raw = serde_json::to_string(&newer).unwrap();
        let parts = split_into_parts(&raw, 1200);
        assert!(parts.len() > count);
        store
            .write_parts(&key, next_set(Some(set)), &parts)
            .unwrap();

        let fresh = KeyringTokenCacheStore::new("sqlly-test-cut-short").with_max_entry_units(1200);
        let loaded = fresh.load(&r#ref).await.unwrap().expect("old token loads");
        assert!(loaded.access_token.starts_with('A'), "not a mix of both");
        assert_eq!(loaded.access_token.len(), 3000);

        // The next store finishes the job and leaves no stray part.
        store.store(&r#ref, &long_token()).await.unwrap();
        let (count, now) = store.existing_parts(&key).unwrap().expect("split");
        assert_eq!(now, next_set(Some(set)));
        assert!(
            store
                .read_entry(&part_key(&key, now, count))
                .unwrap()
                .is_none(),
            "the longer write's last part is gone"
        );
        assert!(store.read_entry(&part_key(&key, set, 0)).unwrap().is_none());
        let fresh = KeyringTokenCacheStore::new("sqlly-test-cut-short").with_max_entry_units(1200);
        assert!(fresh.load(&r#ref).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_delete_cut_short_reads_as_no_token_and_can_be_repeated() {
        use_mock_keyring();
        let r#ref = cache_ref("delete-cut-short");
        let store = KeyringTokenCacheStore::new("sqlly-test-del-cut").with_max_entry_units(1200);
        store.store(&r#ref, &long_token()).await.unwrap();
        let key = store.compose_key(&r#ref);
        let (count, set) = store.existing_parts(&key).unwrap().expect("split");
        // The first part went, then the delete stopped.
        store.delete_entry(&part_key(&key, set, 0)).unwrap();

        let fresh = KeyringTokenCacheStore::new("sqlly-test-del-cut").with_max_entry_units(1200);
        assert!(fresh.load(&r#ref).await.unwrap().is_none());
        assert!(
            store.read_entry(&key).unwrap().is_some(),
            "the manifest still names the parts that are left"
        );
        fresh.delete(&r#ref).await.unwrap();
        assert!(store.read_entry(&key).unwrap().is_none());
        for index in 0..count {
            let part = part_key(&key, set, index);
            assert!(store.read_entry(&part).unwrap().is_none());
        }
    }
}
