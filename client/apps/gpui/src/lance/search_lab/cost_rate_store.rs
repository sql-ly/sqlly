//! The user's cost rates, kept per connection profile in
//! `lance-cost-rates.json` under the SQLLY data directory, next to the other
//! Lance local stores. Rates are the user's own prices, not secrets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sqlly_retrieval::CostRates;

const STORE_FILE_NAME: &str = "lance-cost-rates.json";
const STORE_VERSION: u32 = 1;

static STORE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    /// Connection profile ID → that profile's rates.
    #[serde(default)]
    profiles: BTreeMap<String, CostRates>,
}

fn default_store_path() -> PathBuf {
    // Unit tests must never touch the real store.
    if cfg!(test) {
        return std::env::temp_dir().join(format!(
            "sqlly-lance-cost-rates-test-{}.json",
            std::process::id()
        ));
    }
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join(STORE_FILE_NAME)
}

#[derive(Debug)]
pub(super) enum CostRateStoreError {
    NewerVersion,
    Io(std::io::Error),
}

impl From<std::io::Error> for CostRateStoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl CostRateStoreError {
    pub(super) fn into_display_message(self) -> sqlly_core::DisplayMessage {
        match self {
            Self::NewerVersion => {
                crate::localization::deferred_text("lance.search_lab.rates_store_newer_version")
            }
            Self::Io(error) => sqlly_core::DisplayMessage::raw(error.to_string()),
        }
    }
}

fn read_store(path: &Path) -> Result<StoreFile, CostRateStoreError> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let file: StoreFile = serde_json::from_str(&text)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if file.version > STORE_VERSION {
                return Err(CostRateStoreError::NewerVersion);
            }
            Ok(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(StoreFile {
            version: STORE_VERSION,
            profiles: BTreeMap::new(),
        }),
        Err(error) => Err(CostRateStoreError::Io(error)),
    }
}

/// Saved rates for a profile; unreadable or invalid entries load as none.
pub(super) fn load_rates_at(path: &Path, profile: &str) -> CostRates {
    let _guard = STORE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    read_store(path)
        .ok()
        .and_then(|mut file| file.profiles.remove(profile))
        .filter(|rates| rates.validate().is_ok())
        .unwrap_or_default()
}

pub(super) fn save_rates_at(
    path: &Path,
    profile: &str,
    rates: &CostRates,
) -> Result<(), CostRateStoreError> {
    let _guard = STORE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut file = read_store(path)?;
    file.version = STORE_VERSION;
    if rates.rates.is_empty() {
        file.profiles.remove(profile);
    } else {
        file.profiles.insert(profile.to_owned(), rates.clone());
    }
    let body = serde_json::to_string_pretty(&file)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    crate::fs_safe::write_atomic(path, body.as_bytes()).map_err(CostRateStoreError::Io)
}

pub(super) fn load_rates(profile: &str) -> CostRates {
    load_rates_at(&default_store_path(), profile)
}

pub(super) fn save_rates(profile: &str, rates: &CostRates) -> Result<(), CostRateStoreError> {
    save_rates_at(&default_store_path(), profile, rates)
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::ProviderCostRate;

    use super::*;

    fn rates(per_call: f64) -> CostRates {
        CostRates {
            rates: vec![ProviderCostRate {
                provider: "ollama:embed".into(),
                model: "embed".into(),
                currency: "USD".into(),
                per_call: Some(per_call),
                per_million_input_tokens: None,
            }],
        }
    }

    #[test]
    fn rates_persist_per_profile_and_clearing_removes_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STORE_FILE_NAME);
        assert!(load_rates_at(&path, "a").rates.is_empty());
        save_rates_at(&path, "a", &rates(0.1)).unwrap();
        save_rates_at(&path, "b", &rates(0.2)).unwrap();
        assert_eq!(load_rates_at(&path, "a"), rates(0.1));
        assert_eq!(load_rates_at(&path, "b"), rates(0.2));
        save_rates_at(&path, "a", &CostRates::default()).unwrap();
        assert!(load_rates_at(&path, "a").rates.is_empty());
        assert_eq!(load_rates_at(&path, "b"), rates(0.2));
    }

    #[test]
    fn a_newer_store_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STORE_FILE_NAME);
        std::fs::write(&path, r#"{"version": 99, "profiles": {}}"#).unwrap();
        assert!(save_rates_at(&path, "a", &rates(0.1)).is_err());
        assert!(load_rates_at(&path, "a").rates.is_empty());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("99"));
    }

    #[test]
    fn concurrent_saves_for_distinct_profiles_preserve_all_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STORE_FILE_NAME);
        std::thread::scope(|scope| {
            for index in 0..8usize {
                let path = path.clone();
                scope.spawn(move || {
                    let profile = format!("profile-{index}");
                    save_rates_at(&path, &profile, &rates((index + 1) as f64 * 0.1)).unwrap();
                });
            }
        });
        for index in 0..8usize {
            let profile = format!("profile-{index}");
            assert_eq!(
                load_rates_at(&path, &profile),
                rates((index + 1) as f64 * 0.1)
            );
        }
    }
}
