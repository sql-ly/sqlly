//! Dashboards kept on this computer, in one file. Every change reads the file
//! again and touches one dashboard. A dashboard that another window changed or
//! deleted since it was read is not written over: the save says so instead.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlly_kusto::dashboard::{Dashboard, OpenError};

use crate::fs_safe::{self, StoreLoad};
use crate::localization;

const VERSION: u32 = 1;

/// Kept beside a dashboard's own fields, which never include them, so a file
/// saved for somebody else has neither.
const REVISION: &str = "sqlly_revision";
const IMPORTED: &str = "sqlly_imported";

#[derive(Serialize, Deserialize)]
struct Library {
    version: u32,
    /// As JSON values: one this version cannot read is kept as it is.
    dashboards: Vec<Value>,
}

#[derive(Clone)]
pub(super) struct Store {
    path: PathBuf,
}

/// What the library knows about a dashboard besides the dashboard.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Mark {
    /// New at every save.
    revision: Option<String>,
    /// It came from a file, so somebody else may have written its queries.
    pub imported: bool,
}

pub(super) enum Entry {
    Ready(Box<Dashboard>, Mark),
    /// Kept in the file and never written over.
    Unreadable {
        title: String,
        newer: bool,
    },
}

/// Why changes were not saved.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum SaveError {
    /// Another window saved this dashboard since it was read.
    Changed,
    /// Another window deleted it.
    Gone,
    Failed(String),
}

impl Store {
    pub fn standard() -> Self {
        Self::at(crate::query_history::data_file("kusto-dashboards.json"))
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    fn load(&self) -> Result<Library, String> {
        let library: Library = match fs_safe::load_json_store(&self.path) {
            StoreLoad::Missing => Library {
                version: VERSION,
                dashboards: Vec::new(),
            },
            StoreLoad::Loaded(library) => library,
            StoreLoad::Corrupt { error } => return Err(localization::message(error)),
        };
        if library.version > VERSION {
            return Err(localization::text(
                "kusto_studio.dashboards.list.newer_library",
            ));
        }
        Ok(library)
    }

    fn write(&self, library: &Library) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(library).map_err(|e| e.to_string())?;
        fs_safe::write_atomic(&self.path, &bytes).map_err(save_failed)
    }

    pub fn list(&self) -> Result<Vec<Entry>, String> {
        let entry = |value: &Value| match Dashboard::from_json(&value.to_string()) {
            Ok(dashboard) => Entry::Ready(Box::new(dashboard), mark_of(value)),
            Err(error) => Entry::Unreadable {
                title: value
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                newer: matches!(error, OpenError::Newer(_)),
            },
        };
        Ok(self.load()?.dashboards.iter().map(entry).collect())
    }

    /// The dashboard as it is saved now. `None` when it was deleted.
    pub fn get(&self, id: &str) -> Result<Option<(Dashboard, Mark)>, String> {
        Ok(self.list()?.into_iter().find_map(|entry| match entry {
            Entry::Ready(dashboard, mark) if dashboard.id == id => Some((*dashboard, mark)),
            _ => None,
        }))
    }

    /// Keep a dashboard that is new to this computer.
    pub fn add(&self, dashboard: &Dashboard, imported: bool) -> Result<Mark, String> {
        let mut library = self.load()?;
        let (value, mark) = stamped(dashboard, imported)?;
        library.dashboards.push(value);
        self.write(&library)?;
        Ok(mark)
    }

    /// Save changes to the dashboard that was read with `mark`.
    pub fn save(&self, dashboard: &Dashboard, mark: &Mark) -> Result<Mark, SaveError> {
        let mut library = self.load().map_err(SaveError::Failed)?;
        let old = library
            .dashboards
            .iter_mut()
            .find(|d| id_of(d) == Some(dashboard.id.as_str()))
            .ok_or(SaveError::Gone)?;
        if mark_of(old).revision != mark.revision {
            return Err(SaveError::Changed);
        }
        let (value, mark) = stamped(dashboard, mark.imported).map_err(SaveError::Failed)?;
        *old = value;
        self.write(&library).map_err(SaveError::Failed)?;
        Ok(mark)
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        let mut library = self.load()?;
        library.dashboards.retain(|d| id_of(d) != Some(id));
        self.write(&library)
    }
}

/// `dashboard` as it is written, with a new revision.
fn stamped(dashboard: &Dashboard, imported: bool) -> Result<(Value, Mark), String> {
    let mut value = serde_json::to_value(dashboard).map_err(save_failed)?;
    // JSON has no infinity: a limit that held one could not be read back, and
    // the whole dashboard would be lost.
    if Dashboard::from_json(&value.to_string()).is_err() {
        return Err(localization::text(
            "kusto_studio.dashboards.save.not_readable",
        ));
    }
    let revision = uuid::Uuid::new_v4().to_string();
    value[REVISION] = Value::from(revision.clone());
    if imported {
        value[IMPORTED] = Value::from(true);
    }
    let mark = Mark {
        revision: Some(revision),
        imported,
    };
    Ok((value, mark))
}

fn save_failed(error: impl std::fmt::Display) -> String {
    localization::format(
        "kusto_studio.dashboards.list.save_failed",
        &[("reason", error.to_string())],
    )
}

fn id_of(value: &Value) -> Option<&str> {
    value.get("id").and_then(Value::as_str)
}

fn mark_of(value: &Value) -> Mark {
    Mark {
        revision: value
            .get(REVISION)
            .and_then(Value::as_str)
            .map(str::to_string),
        imported: value
            .get(IMPORTED)
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}
