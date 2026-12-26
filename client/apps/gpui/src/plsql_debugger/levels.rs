//! The optimization level a unit had before SQLly compiled it for debugging.
//! Some Oracle versions leave it at 1 afterwards, so it is kept on disk until
//! SQLly has removed the debug information again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionProfile, DisplayMessage, StudioError};
use sqlly_engines::oracle::debug::DebugSource;

use crate::fs_safe::{StoreLoad, load_json_store};

/// Held from reading the file until it is written, so two tabs keep each
/// other's levels. It does not reach a second running SQLly: when both compile
/// at the same moment, the last one to write wins, and the level the other
/// saved is asked for when its debug information is removed.
static WRITING: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedLevel {
    pub level: i64,
    pub saved: DateTime<Utc>,
}

impl SavedLevel {
    pub fn date(&self) -> String {
        let saved = self.saved.with_timezone(&Local);
        saved.format("%Y-%m-%d %H:%M").to_string()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Levels(BTreeMap<String, SavedLevel>);

/// The database a level belongs to. A connection can be pointed at another
/// server, so its id is not enough; `database` is the name it gives itself.
pub fn place(profile: &ConnectionProfile, database: &str) -> String {
    let tunnel = profile
        .ssh_tunnel
        .as_ref()
        .map(|ssh| format!("{}>", ssh.target.host))
        .unwrap_or_default();
    format!(
        "{}@{tunnel}{}:{}/{database}",
        profile.id.0, profile.server, profile.port
    )
}

fn key(place: &str, source: &DebugSource) -> String {
    let unit = &source.unit;
    format!(
        "{place}/{}/{}/{}",
        source.program_type, unit.owner, unit.name
    )
}

impl Levels {
    /// An unreadable file is an error: saving over it would lose the levels.
    pub fn load(path: &Path) -> Result<Self, DisplayMessage> {
        match load_json_store(path) {
            StoreLoad::Missing => Ok(Self::default()),
            StoreLoad::Loaded(levels) => Ok(levels),
            StoreLoad::Corrupt { error } => Err(error),
        }
    }

    /// Change what is stored, in one step for all of this app's tabs.
    pub fn update(path: &Path, change: impl FnOnce(&mut Self)) -> Result<(), StudioError> {
        let _guard = WRITING.lock();
        let mut levels = Self::load(path).map_err(StudioError::QueryExecutionMessage)?;
        change(&mut levels);
        let json = serde_json::to_vec_pretty(&levels).map_err(std::io::Error::from)?;
        Ok(crate::fs_safe::write_atomic(path, &json)?)
    }

    /// Only code without debug information still has its own level.
    pub fn remember(&mut self, place: &str, source: &DebugSource, saved: DateTime<Utc>) {
        if let Some(level) = source.optimize_level
            && !source.compiled_for_debug
        {
            self.0
                .insert(key(place, source), SavedLevel { level, saved });
        }
    }

    pub fn saved(&self, place: &str, source: &DebugSource) -> Option<&SavedLevel> {
        self.0.get(&key(place, source))
    }

    pub fn forget(&mut self, place: &str, source: &DebugSource) {
        self.0.remove(&key(place, source));
    }
}

/// Move an unreadable file out of the way, never over another one. Returns
/// where it went.
pub fn rename_aside(path: &Path) -> std::io::Result<PathBuf> {
    let _guard = WRITING.lock();
    let aside = (1..)
        .map(|n| path.with_extension(format!("unreadable-{n}.json")))
        .find(|aside| !aside.exists())
        .unwrap_or_else(|| path.with_extension("unreadable.json"));
    std::fs::rename(path, &aside)?;
    Ok(aside)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_engines::oracle::debug::{DebugUnit, DebugUnitKind};

    fn source(level: i64, compiled_for_debug: bool) -> DebugSource {
        DebugSource {
            unit: DebugUnit {
                owner: "APP".into(),
                name: "PKG".into(),
                kind: DebugUnitKind::PackageBody,
            },
            program_type: "PACKAGE BODY".into(),
            text: String::new(),
            compiled_for_debug,
            valid: true,
            optimize_level: Some(level),
            wrapped: false,
        }
    }

    #[test]
    fn a_level_is_kept_until_it_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.json");
        let now = Utc::now();
        Levels::update(&path, |levels| {
            levels.remember("db", &source(3, false), now);
            // Compiled for debugging at level 1: that is not its own level.
            levels.remember("db", &source(1, true), now);
        })
        .unwrap();
        let levels = Levels::load(&path).unwrap();
        let saved = levels.saved("db", &source(1, true)).unwrap();
        assert_eq!((saved.level, saved.saved), (3, now));
        assert_eq!(levels.saved("other", &source(1, true)), None);
        Levels::update(&path, |levels| levels.forget("db", &source(3, false))).unwrap();
        let levels = Levels::load(&path).unwrap();
        assert_eq!(levels.saved("db", &source(1, true)), None);
    }

    #[test]
    fn an_unreadable_file_is_only_ever_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.json");
        std::fs::write(&path, "{").unwrap();
        assert!(Levels::load(&path).is_err());
        assert!(Levels::update(&path, |_| ()).is_err());
        let first = rename_aside(&path).unwrap();
        assert!(Levels::load(&path).unwrap().0.is_empty());
        std::fs::write(&path, "[").unwrap();
        let second = rename_aside(&path).unwrap();
        assert_eq!(std::fs::read_to_string(first).unwrap(), "{");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "[");
    }

    #[test]
    fn a_connection_pointed_elsewhere_has_other_levels() {
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "pw".into(),
        };
        let here = ConnectionProfile::sql_login("demo", "one", "app", secret);
        let mut there = here.clone();
        there.server = "two".into();
        assert_ne!(place(&here, "FREE/PDB1"), place(&there, "FREE/PDB1"));
        assert_ne!(place(&here, "FREE/PDB1"), place(&here, "FREE/PDB2"));
        there.server = here.server.clone();
        assert_eq!(place(&here, "FREE/PDB1"), place(&there, "FREE/PDB1"));
    }
}
