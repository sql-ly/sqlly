//! The app's own library of reviews, encrypted at rest with the same key as saved security
//! snapshots: a review lists every account and right on a server.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::merge::{Kept, Saved, combine};
use super::model::{AccessReview, Integrity, ReviewFileError};
use crate::security_simulator::{
    KeyringSnapshotKey, SnapshotKeyProvider, SnapshotMasterKey, SnapshotStoreError, lock_file,
    open_sealed, seal_to_file,
};

const MAGIC: &[u8; 4] = b"SQAR";
const EXTENSION: &str = "sqlly-review";
const LOCK_FILE: &str = "library.lock";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewStoreError {
    Storage(SnapshotStoreError),
    Damaged {
        detail: String,
    },
    /// Intact, but written by another version of SQLly.
    OtherFormat(ReviewFileError),
}

impl std::fmt::Display for ReviewStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "{e}"),
            Self::OtherFormat(e) => write!(f, "{e}"),
            Self::Damaged { detail } => write!(f, "the saved review is damaged: {detail}"),
        }
    }
}

impl std::error::Error for ReviewStoreError {}

impl From<SnapshotStoreError> for ReviewStoreError {
    fn from(e: SnapshotStoreError) -> Self {
        Self::Storage(e)
    }
}

/// What the list shows without opening every review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSummary {
    /// The key in the library.
    pub id: String,
    /// The id of the review itself, when this is a second copy of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_of: Option<String>,
    pub name: String,
    pub finished_at_utc: String,
    pub servers: Vec<String>,
    pub items: usize,
    pub decided: usize,
    pub incomplete: bool,
}

impl ReviewSummary {
    pub fn of(review: &AccessReview) -> Self {
        Self {
            id: review.library_id().to_string(),
            copy_of: review.library_copy.as_ref().map(|_| review.id.clone()),
            name: review.library_name(),
            finished_at_utc: review.finished_at_utc.clone(),
            servers: review.servers.iter().map(|s| s.address.clone()).collect(),
            items: review.items.len(),
            decided: super::decisions::current_decisions(review).len(),
            incomplete: review.is_incomplete(),
        }
    }
}

/// The saved reviews, below the user's local data folder. "Clear all data" asks here too.
pub fn library_folder(data_local: &Path) -> PathBuf {
    data_local.join("sqlly").join("access-reviews")
}

/// Whether `private_file` gives this name to a file of this library until it is complete:
/// `.<review id>.<extension>.<id>.tmp`.
fn is_unfinished(name: &str) -> bool {
    let id = |part: Option<&str>| part.is_some_and(|p| uuid::Uuid::parse_str(p).is_ok());
    let mut parts = name.split('.');
    parts.next() == Some("")
        && id(parts.next())
        && matches!(parts.next(), Some(EXTENSION | "summary"))
        && id(parts.next())
        && parts.next() == Some("tmp")
        && parts.next().is_none()
}

#[derive(Clone)]
pub struct ReviewStore {
    root: PathBuf,
    keys: Arc<dyn SnapshotKeyProvider>,
}

impl ReviewStore {
    pub fn new(root: impl Into<PathBuf>, keys: Arc<dyn SnapshotKeyProvider>) -> Self {
        Self {
            root: root.into(),
            keys,
        }
    }

    pub fn default_user_store() -> Option<Self> {
        Some(Self::new(
            library_folder(&dirs::data_local_dir()?),
            Arc::new(KeyringSnapshotKey::default()),
        ))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, id: &str, extension: &str) -> Result<PathBuf, ReviewStoreError> {
        // Ids are UUIDs, but a review can be imported from someone else's file.
        match uuid::Uuid::parse_str(id) {
            Ok(id) => Ok(self.root.join(format!("{id}.{extension}"))),
            Err(_) => Err(ReviewStoreError::Damaged {
                detail: "its id is not valid".to_string(),
            }),
        }
    }

    /// Another window or another SQLly may have saved the same review since this copy was loaded.
    /// So what is there is read first, and nothing that only the saved copy has is lost: the two
    /// are put together, or kept side by side. Returns the review as it is saved now.
    pub fn save(&self, review: &AccessReview) -> Result<Saved, ReviewStoreError> {
        // The system may ask the user before it gives the key out. Asked here, that usually happens
        // while no other SQLly waits. After "Allow" instead of "Always Allow" the system can ask
        // again at the second read below, and then other SQLly programs wait for the answer.
        self.keys.load()?;
        let _lock = self.lock()?;
        self.clear_unfinished();
        // Read again: another SQLly may have stored the first key, or a new one, since then. Only
        // here is one made, so two programs never seal their first reviews with different keys.
        let key = self.keys.load_or_create()?;
        let saved = self.beside_what_is_there(review, &key)?;
        self.write(&saved.review, &key)?;
        Ok(saved)
    }

    /// Deletes what a save left behind that was killed halfway. Call it with the lock held: then no
    /// SQLly that knows the lock is writing. One day of age covers those that do not.
    fn clear_unfinished(&self) {
        const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let old = entry.metadata().is_ok_and(|m| {
                m.is_file()
                    && (m.modified().ok())
                        .and_then(|at| at.elapsed().ok())
                        .is_some_and(|age| age > DAY)
            });
            if old && entry.file_name().to_str().is_some_and(is_unfinished) {
                // Left for the next save when it cannot be deleted now.
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn beside_what_is_there(
        &self,
        review: &AccessReview,
        key: &SnapshotMasterKey,
    ) -> Result<Saved, ReviewStoreError> {
        let id = review.library_id();
        let path = self.path(id, EXTENSION)?;
        let there = path.try_exists().map_err(|e| SnapshotStoreError::Read {
            snapshot_id: id.to_string(),
            detail: e.to_string(),
        })?;
        if !there {
            return Ok(Saved::alone(review.clone()));
        }
        match self.load_with(id, key) {
            Ok((there, integrity)) if integrity.is_intact() => Ok(combine(&there, review.clone())),
            // Damaged, or from a newer version of SQLly: it may still hold decisions.
            Ok(_)
            | Err(
                ReviewStoreError::Damaged { .. }
                | ReviewStoreError::OtherFormat(_)
                | ReviewStoreError::Storage(
                    SnapshotStoreError::Truncated
                    | SnapshotStoreError::BadMagic
                    | SnapshotStoreError::UnsupportedVersion { .. }
                    | SnapshotStoreError::Decrypt,
                ),
            ) => Ok(Saved::beside(review.clone(), Kept::Unread)),
            // No access right now. Trying again may work.
            Err(e) => Err(e),
        }
    }

    /// Held while a review is read, put together and written, by every SQLly on this library.
    /// The lock on the shared key comes after this one, never before it.
    fn lock(&self) -> Result<std::fs::File, ReviewStoreError> {
        lock_file(&self.root.join(LOCK_FILE)).map_err(|e| {
            SnapshotStoreError::Write {
                detail: e.to_string(),
            }
            .into()
        })
    }

    fn write(
        &self,
        review: &AccessReview,
        key: &SnapshotMasterKey,
    ) -> Result<(), ReviewStoreError> {
        let id = review.library_id();
        let path = self.path(id, EXTENSION)?;
        let summary_path = self.path(id, "summary")?;
        let contents = review.to_library_json();
        seal_to_file(&path, MAGIC, id, contents.as_bytes(), key)?;
        let summary = serde_json::to_vec(&ReviewSummary::of(review)).map_err(|e| {
            ReviewStoreError::Damaged {
                detail: e.to_string(),
            }
        })?;
        seal_to_file(&summary_path, MAGIC, id, &summary, key)?;
        Ok(())
    }

    pub fn load(&self, id: &str) -> Result<(AccessReview, Integrity), ReviewStoreError> {
        self.load_with(id, &self.key_to_read()?)
    }

    /// Reading stores no key. Without one nothing opens, just as with a new one.
    fn key_to_read(&self) -> Result<SnapshotMasterKey, ReviewStoreError> {
        Ok(self
            .keys
            .load()?
            .unwrap_or_else(SnapshotMasterKey::generate))
    }

    fn load_with(
        &self,
        id: &str,
        key: &SnapshotMasterKey,
    ) -> Result<(AccessReview, Integrity), ReviewStoreError> {
        let bytes = open_sealed(&self.path(id, EXTENSION)?, MAGIC, id, key)?;
        AccessReview::from_json(&String::from_utf8_lossy(&bytes)).map_err(|e| match e {
            ReviewFileError::NewerFormat { .. } | ReviewFileError::OlderFormat { .. } => {
                ReviewStoreError::OtherFormat(e)
            }
            e => ReviewStoreError::Damaged {
                detail: e.to_string(),
            },
        })
    }

    /// Every saved copy of a review. An error means a copy may be there that was not read, so
    /// the caller must not write over it.
    pub fn copies_of(&self, review_id: &str) -> Result<Vec<AccessReview>, ReviewStoreError> {
        let first = self.path(review_id, EXTENSION)?;
        let mut ids: Vec<String> = (self.list()?.0.into_iter())
            .filter(|s| s.copy_of.as_deref() == Some(review_id))
            .map(|s| s.id)
            .collect();
        let there = first.try_exists().map_err(|e| SnapshotStoreError::List {
            detail: e.to_string(),
        })?;
        if there {
            ids.insert(0, review_id.to_string());
        }
        ids.iter()
            .map(|id| match self.load(id)? {
                (review, integrity) if integrity.is_intact() => Ok(review),
                _ => Err(ReviewStoreError::Damaged {
                    detail: "it does not match its own hashes".to_string(),
                }),
            })
            .collect()
    }

    /// Newest first. The count is of reviews that are there but cannot be opened.
    pub fn list(&self) -> Result<(Vec<ReviewSummary>, usize), ReviewStoreError> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => {
                return Err(SnapshotStoreError::List {
                    detail: e.to_string(),
                }
                .into());
            }
        };
        let ids: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                Some(name.strip_suffix(&format!(".{EXTENSION}"))?.to_string())
            })
            .collect();
        if ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let key = self.key_to_read()?;
        let (mut found, mut unreadable) = (Vec::new(), 0);
        for id in ids {
            let summary = self
                .path(&id, "summary")
                .ok()
                .and_then(|p| open_sealed(&p, MAGIC, &id, &key).ok())
                .and_then(|b| serde_json::from_slice::<ReviewSummary>(&b).ok())
                // The summary is a shortcut; fall back to the review itself.
                .or_else(|| self.load(&id).ok().map(|(r, _)| ReviewSummary::of(&r)));
            match summary {
                Some(s) => found.push(s),
                None => unreadable += 1,
            }
        }
        found.sort_by(|a, b| b.finished_at_utc.cmp(&a.finished_at_utc));
        Ok((found, unreadable))
    }

    pub fn delete(&self, id: &str) -> Result<(), ReviewStoreError> {
        let _lock = self.lock()?;
        for extension in [EXTENSION, "summary"] {
            match crate::private_file::remove_file(&self.path(id, extension)?) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(SnapshotStoreError::Write {
                        detail: e.to_string(),
                    }
                    .into());
                }
                _ => {}
            }
        }
        Ok(())
    }
}
