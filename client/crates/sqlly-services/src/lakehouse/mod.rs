//! Lakehouse: join files in object storage with small warehouse extracts in
//! an embedded DuckDB, then turn the SQL into the warehouse's dialect.
//!
//! [`session::Session`] is what the desktop surface talks to. What is saved
//! ([`State`]) names places and sign-in methods, never a credential.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlly_core::{DatabaseType, DisplayMessage};
use sqlly_engines::duckdb::local_store::LocalStoreError;

pub mod browse;
pub mod extensions;
pub mod location;
pub mod session;
pub mod sign_in;
pub mod translate;

use extensions::Extension;
use location::{Format, Location};
use sign_in::SignIn;

/// `<data dir>/SQLLY/lakehouse`, beside the notebooks.
pub fn default_root() -> PathBuf {
    let notebooks = crate::notebook::data_dir();
    notebooks
        .parent()
        .map_or_else(|| notebooks.clone(), Path::to_path_buf)
        .join("lakehouse")
}

/// Data attached from a file or an object store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub id: String,
    /// The name it has in local SQL.
    pub name: String,
    pub location: Location,
    pub format: Format,
    #[serde(default)]
    pub sign_in: SignIn,
    /// The table that holds the same data in the warehouse, as typed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub warehouse_table: String,
}

/// Rows pulled from a connection and kept in the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extract {
    pub name: String,
    pub profile_id: String,
    pub connection: String,
    pub engine: DatabaseType,
    pub sql: String,
    pub rows: u64,
    /// The pull stopped at the row limit or the size limit.
    pub limited: bool,
    /// Columns whose values were replaced before they were stored.
    pub masked: Vec<String>,
    pub pulled_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub sources: Vec<Source>,
    #[serde(default)]
    pub extracts: Vec<Extract>,
    #[serde(default)]
    pub sql: String,
}

const STATE_FILE: &str = "lakehouse.json";

impl State {
    /// The saved state, empty when there is none. A damaged file is an error,
    /// so that saving never replaces it unseen.
    pub fn load(root: &Path) -> Result<Self, LakeError> {
        match std::fs::read(root.join(STATE_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(LakeError::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(LakeError::other(error)),
        }
    }

    pub fn save(&self, root: &Path) -> Result<(), LakeError> {
        let bytes = serde_json::to_vec_pretty(self).map_err(LakeError::other)?;
        write_whole(&root.join(STATE_FILE), &bytes)
    }

    pub fn has_name(&self, name: &str) -> bool {
        self.sources
            .iter()
            .map(|source| &source.name)
            .chain(self.extracts.iter().map(|extract| &extract.name))
            .any(|taken| taken.eq_ignore_ascii_case(name))
    }

    /// `wanted` as a free relation name: letters, digits and underscores.
    pub fn free_name(&self, wanted: &str) -> String {
        let stem = wanted.split('.').next().unwrap_or_default();
        let mut base: String = stem
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .take(40)
            .collect();
        if !base.starts_with(|c: char| c.is_ascii_alphabetic()) {
            base.insert_str(0, "data_");
        }
        let mut name = base.clone();
        let mut next = 2;
        while self.has_name(&name) {
            name = format!("{base}_{next}");
            next += 1;
        }
        name
    }
}

/// Write beside `path`, then move into place.
fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), LakeError> {
    let folder = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder).map_err(LakeError::other)?;
    let mut file = tempfile::NamedTempFile::new_in(folder).map_err(LakeError::other)?;
    std::io::Write::write_all(&mut file, bytes).map_err(LakeError::other)?;
    file.persist(path)
        .map_err(|error| LakeError::other(error.error))?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub enum LakeError {
    /// These DuckDB extensions are not on this machine; ask before fetching.
    ExtensionsNeeded(Vec<Extension>),
    Cancelled,
    Message(DisplayMessage),
}

impl LakeError {
    /// Text from the system or a server, shown as it is.
    pub fn other(error: impl std::fmt::Display) -> Self {
        Self::Message(DisplayMessage::raw(error.to_string()))
    }

    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::ExtensionsNeeded(names) => {
                let names: Vec<&str> = names.iter().map(|e| e.name()).collect();
                let names = names.join(", ");
                DisplayMessage::new(
                    "workbench.lakehouse.extensions_needed",
                    format!("This needs DuckDB extensions that are not on this computer: {names}."),
                )
                .with_arg("names", names)
            }
            Self::Cancelled => DisplayMessage::new("workbench.lakehouse.stopped", "Stopped."),
            Self::Message(message) => message.clone(),
        }
    }
}

impl From<LocalStoreError> for LakeError {
    fn from(error: LocalStoreError) -> Self {
        match error {
            LocalStoreError::Canceled => Self::Cancelled,
            LocalStoreError::Engine(text) => Self::other(without_signature(text)),
            LocalStoreError::RelationExists(name) => name_taken(&name),
            other => Self::other(other),
        }
    }
}

/// `text` without the signature of an Azure SAS token. An error of the storage
/// service can quote the address it was asked for.
fn without_signature(mut text: String) -> String {
    const MARK: &str = "sig=";
    let mut from = 0;
    while let Some(at) = text[from..].to_ascii_lowercase().find(MARK) {
        let start = from + at + MARK.len();
        let end = text[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '&' | ';' | '\'' | '"' | '<' | ')'))
            .map_or(text.len(), |at| start + at);
        text.replace_range(start..end, "***");
        from = start + "***".len();
    }
    text
}

pub fn name_taken(name: &str) -> LakeError {
    LakeError::Message(
        DisplayMessage::new(
            "workbench.lakehouse.name_taken",
            format!("The name {name} is already in use here."),
        )
        .with_arg("name", name),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_never_quotes_a_storage_signature() {
        let quoted =
            "GET https://a.dfs.core.windows.net/c/x?sv=2024&Sig=ab%2Fc%3D&se=1 and 'sig=zz' failed";
        let error = LakeError::from(LocalStoreError::Engine(quoted.into()));
        assert_eq!(
            error.message().fallback(),
            "GET https://a.dfs.core.windows.net/c/x?sv=2024&Sig=***&se=1 and 'sig=***' failed"
        );
        assert_eq!(without_signature("design=1".into()), "design=1");
    }

    #[test]
    fn a_damaged_state_file_is_reported_and_kept() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(State::load(root.path()).unwrap(), State::default());
        let state = State {
            sql: "SELECT 1".into(),
            ..State::default()
        };
        state.save(root.path()).unwrap();
        assert_eq!(State::load(root.path()).unwrap(), state);
        std::fs::write(root.path().join(STATE_FILE), b"{ no").unwrap();
        assert!(State::load(root.path()).is_err());
    }

    #[test]
    fn names_are_made_usable_and_unique() {
        let mut state = State::default();
        assert_eq!(state.free_name("Orders 2026.parquet"), "orders_2026");
        assert_eq!(state.free_name("2026"), "data_2026");
        assert_eq!(state.free_name(""), "data_");
        state.extracts.push(Extract {
            name: "ORDERS".into(),
            profile_id: String::new(),
            connection: String::new(),
            engine: DatabaseType::Snowflake,
            sql: String::new(),
            rows: 0,
            limited: false,
            masked: Vec::new(),
            pulled_at: String::new(),
        });
        assert_eq!(state.free_name("orders"), "orders_2");
    }
}
