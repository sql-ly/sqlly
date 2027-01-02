//! A data dictionary kept as files in a repository, and what depends on a
//! table or column.
//!
//! - [`catalog`] reads what the files describe.
//! - [`page`] renders one table and reads people's edits back from it.
//! - [`merge`] joins a description from the file, the database and the last
//!   time both agreed, without losing one.
//! - [`project`] plans, checks and writes the folder.
//! - [`references`] finds the tables and columns SQL text uses.
//! - [`usage`] counts uses from query history and server counters.
//! - [`impact`] answers what breaks when a table or column changes.

pub mod catalog;
mod diagram;
pub mod impact;
pub mod merge;
pub mod page;
pub mod project;
pub mod references;
pub mod sources;
pub mod usage;

use crate::tool_read::ReadError;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DictionaryError {
    #[error(transparent)]
    Read(#[from] ReadError),
    /// The engine has no tables to describe.
    #[error("{0} has no tables to describe")]
    NoTables(&'static str),
    /// More rows than one read keeps. Files from part of a catalog would
    /// drop the rest, so nothing is built.
    #[error("the catalog is too large to read whole ({0})")]
    TooLarge(&'static str),
    #[error("{path}: {why}")]
    File { path: String, why: String },
    /// Something in the folder was not written by this tool.
    #[error("{0} is not part of a data dictionary; choose another folder")]
    NotOurs(String),
    /// None of the documented tables is in this database.
    #[error(
        "none of the {0} documented tables is in this database; this looks like the wrong connection"
    )]
    OtherDatabase(usize),
    #[error("{0} has unresolved merge markers")]
    MergeMarkers(String),
    #[error("{0} changed while the files were being prepared; try again")]
    ChangedMeanwhile(String),
    #[error("no table or view is called {0}")]
    UnknownTarget(String),
    #[error("{name} is in more than one schema: {schemas}")]
    AmbiguousTarget { name: String, schemas: String },
    #[error("the audit trail could not be written: {0}")]
    Audit(String),
}

impl DictionaryError {
    pub(crate) fn file(path: &std::path::Path, why: impl std::fmt::Display) -> Self {
        Self::File {
            path: path.display().to_string(),
            why: why.to_string(),
        }
    }
}
