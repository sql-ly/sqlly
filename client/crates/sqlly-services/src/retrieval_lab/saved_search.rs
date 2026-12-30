//! Named saved searches for the Lance search playground (spec 6.7).
//!
//! Each saved search is one pretty-printed JSON file named `{id}.json` in
//! [`default_directory`] (`<data dir>/SQLLY/saved-searches`), next to the
//! Search Lab presets in `retrieval-presets/`, so the explorer can index both
//! the same way. A saved search freezes the configuration and the dataset
//! version it ran against; the query text and vector are stored only when the
//! user allows it.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlly_lance::{DistanceMetric, SearchMode};
use sqlly_retrieval::RerankerMetadata;
use thiserror::Error;

/// The on-disk format version; files with a newer version are refused.
pub const SAVED_SEARCH_FORMAT: u32 = 1;
pub const SAVED_SEARCHES_DIRECTORY: &str = "saved-searches";
pub const MAX_SAVED_SEARCH_NAME_CHARS: usize = 120;

#[derive(Debug, Error)]
pub enum SavedSearchError {
    #[error(
        "enter a name of 1 to {MAX_SAVED_SEARCH_NAME_CHARS} characters without control characters"
    )]
    InvalidName,
    #[error("a saved search named `{0}` already exists for this table")]
    DuplicateName(String),
    #[error("no saved search has the ID `{0}`")]
    NotFound(String),
    #[error("`{path}` is not a saved search: {detail}")]
    Invalid { path: PathBuf, detail: String },
    #[error(
        "`{path}` uses saved-search format {found}; this build reads format {SAVED_SEARCH_FORMAT}"
    )]
    UnsupportedFormat { path: PathBuf, found: u32 },
    #[error("saved search I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("could not serialize the saved search: {0}")]
    Serialize(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, SavedSearchError>;

/// The query mode of the search playground.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedSearchMode {
    Vector,
    FilteredVector,
    FullText,
    Hybrid,
}

impl SavedSearchMode {
    pub fn uses_vector(self) -> bool {
        matches!(self, Self::Vector | Self::FilteredVector | Self::Hybrid)
    }

    pub fn uses_text(self) -> bool {
        matches!(self, Self::FullText | Self::Hybrid)
    }

    pub fn uses_filter(self) -> bool {
        !matches!(self, Self::Vector)
    }
}

/// When a filter runs relative to the search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedFilterStage {
    PreFilter,
    PostFilter,
}

/// Everything about a search except its inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedSearchConfig {
    pub mode: SavedSearchMode,
    pub top_k: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_column: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<DistanceMetric>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<SearchMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_column: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_stage: Option<SavedFilterStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rrf_rank_constant: Option<u32>,
    /// Hybrid with linear fusion: the vector half's weight. `None` means RRF.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear_vector_weight: Option<f32>,
    /// Hybrid: the reranker, without its API key (which is never stored).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reranker: Option<RerankerMetadata>,
}

/// The query inputs, kept only when the user allows storing them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedSearchInputs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<Vec<f32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedSearch {
    pub format: u32,
    pub id: String,
    pub name: String,
    pub connection_id: String,
    pub table: String,
    /// The dataset version the search was saved against; `None` when the
    /// version was not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_version: Option<u64>,
    pub config: SavedSearchConfig,
    /// `None` when the user chose not to store query inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<SavedSearchInputs>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl SavedSearch {
    /// A new saved search. With `store_inputs` false the query text and
    /// vector are dropped before anything is written.
    pub fn new(
        name: &str,
        connection_id: impl Into<String>,
        table: impl Into<String>,
        pinned_version: Option<u64>,
        config: SavedSearchConfig,
        inputs: SavedSearchInputs,
        store_inputs: bool,
    ) -> Result<Self> {
        let name = validate_name(name)?;
        let now = Utc::now();
        Ok(Self {
            format: SAVED_SEARCH_FORMAT,
            id: uuid::Uuid::new_v4().to_string(),
            name,
            connection_id: connection_id.into(),
            table: table.into(),
            pinned_version,
            config,
            inputs: store_inputs.then_some(inputs),
            created_at: now,
            updated_at: now,
        })
    }

    pub fn inputs_stored(&self) -> bool {
        self.inputs.is_some()
    }
}

pub fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_SAVED_SEARCH_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(SavedSearchError::InvalidName);
    }
    Ok(name.to_owned())
}

/// `<data dir>/SQLLY/saved-searches`, beside `retrieval-presets`.
pub fn default_directory() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join(SAVED_SEARCHES_DIRECTORY)
}

/// One directory of saved-search files.
#[derive(Debug, Clone)]
pub struct SavedSearchStore {
    directory: PathBuf,
}

impl SavedSearchStore {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn open_default() -> Self {
        Self::new(default_directory())
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Every saved search, by name then ID. Unreadable files are returned
    /// separately so one bad file never hides the rest.
    pub fn list(&self) -> Result<(Vec<SavedSearch>, Vec<SavedSearchError>)> {
        let entries = match std::fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), Vec::new()));
            }
            Err(error) => return Err(error.into()),
        };
        let mut searches = Vec::new();
        let mut failures = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            match read_file(&path) {
                Ok(search) => searches.push(search),
                Err(error) => failures.push(error),
            }
        }
        searches.sort_by_cached_key(|search| (search.name.to_lowercase(), search.id.clone()));
        Ok((searches, failures))
    }

    /// The saved searches of one table on one connection.
    pub fn list_for(&self, connection_id: &str, table: &str) -> Result<Vec<SavedSearch>> {
        Ok(self
            .list()?
            .0
            .into_iter()
            .filter(|search| search.connection_id == connection_id && search.table == table)
            .collect())
    }

    pub fn load(&self, id: &str) -> Result<SavedSearch> {
        let path = self.path_for(id)?;
        if !path.exists() {
            return Err(SavedSearchError::NotFound(id.to_owned()));
        }
        read_file(&path)
    }

    /// Writes a new saved search. Names are unique per connection and table,
    /// ignoring case.
    pub fn save(&self, search: &SavedSearch) -> Result<PathBuf> {
        validate_name(&search.name)?;
        self.reject_duplicate_name(search, &search.name)?;
        self.write(search)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<SavedSearch> {
        let name = validate_name(name)?;
        let mut search = self.load(id)?;
        self.reject_duplicate_name(&search, &name)?;
        search.name = name;
        search.updated_at = Utc::now();
        self.write(&search)?;
        Ok(search)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let path = self.path_for(id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(SavedSearchError::NotFound(id.to_owned()))
            }
            Err(error) => Err(error.into()),
        }
    }

    fn reject_duplicate_name(&self, search: &SavedSearch, name: &str) -> Result<()> {
        let wanted = name.to_lowercase();
        let clash = self
            .list_for(&search.connection_id, &search.table)?
            .into_iter()
            .any(|other| other.id != search.id && other.name.to_lowercase() == wanted);
        if clash {
            return Err(SavedSearchError::DuplicateName(name.to_owned()));
        }
        Ok(())
    }

    fn path_for(&self, id: &str) -> Result<PathBuf> {
        let parsed =
            uuid::Uuid::parse_str(id).map_err(|_| SavedSearchError::NotFound(id.into()))?;
        Ok(self.directory.join(format!("{parsed}.json")))
    }

    /// Writes through a temporary file in the same directory and renames it
    /// into place, so a crash never leaves a half-written search.
    fn write(&self, search: &SavedSearch) -> Result<PathBuf> {
        let path = self.path_for(&search.id)?;
        crate::lance_util::write_json_atomic(&path, search)?;
        Ok(path)
    }
}

#[derive(Deserialize)]
struct SavedSearchFormatProbe {
    format: Option<u64>,
}

fn read_file(path: &Path) -> Result<SavedSearch> {
    let file = std::fs::File::open(path)?;
    let reader = std::io::BufReader::new(file);
    let search: SavedSearch = match serde_json::from_reader(reader) {
        Ok(search) => search,
        Err(parse_error) => {
            if let Ok(probe_file) = std::fs::File::open(path)
                && let Ok(probe) = serde_json::from_reader::<_, SavedSearchFormatProbe>(
                    std::io::BufReader::new(probe_file),
                )
                && let Some(found) = probe.format
                && found > u64::from(SAVED_SEARCH_FORMAT)
            {
                return Err(SavedSearchError::UnsupportedFormat {
                    path: path.to_owned(),
                    found: u32::try_from(found).unwrap_or(u32::MAX),
                });
            }
            return Err(SavedSearchError::Invalid {
                path: path.to_owned(),
                detail: parse_error.to_string(),
            });
        }
    };
    if search.format > SAVED_SEARCH_FORMAT {
        return Err(SavedSearchError::UnsupportedFormat {
            path: path.to_owned(),
            found: search.format,
        });
    }
    validate_name(&search.name).map_err(|error| SavedSearchError::Invalid {
        path: path.to_owned(),
        detail: error.to_string(),
    })?;
    Ok(search)
}
