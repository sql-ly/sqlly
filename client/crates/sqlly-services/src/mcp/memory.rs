//! What agents have been told about a database, kept between sessions in one
//! owner-only file on this machine.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::mcp::proposals::write_owner_only_atomic;

const MAX_NOTES: usize = 2_000;
const MAX_TITLE_CHARS: usize = 120;
const MAX_TEXT_CHARS: usize = 4_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub id: Uuid,
    pub connection: Uuid,
    pub database: String,
    pub title: String,
    pub text: String,
    pub saved_at: DateTime<Utc>,
    /// The agent key that wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_key: Option<Uuid>,
}

/// Whose notes a session works with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Author {
    /// Every note. New ones are signed with the key, when there is one.
    Any(Option<Uuid>),
    /// Only the notes of this key: what others wrote may tell about tables
    /// it cannot see.
    Only(Uuid),
}

impl Author {
    fn key(self) -> Option<Uuid> {
        match self {
            Self::Any(key) => key,
            Self::Only(key) => Some(key),
        }
    }

    fn sees(self, note: &Note) -> bool {
        match self {
            Self::Any(_) => true,
            Self::Only(key) => note.agent_key == Some(key),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    notes: Vec<Note>,
}

pub fn memory_path() -> PathBuf {
    if let Ok(path) = std::env::var("SQLLY_MCP_MEMORY_PATH") {
        return PathBuf::from(path);
    }
    dirs::data_dir()
        .map(|dir| dir.join("SQLLY"))
        .unwrap_or_default()
        .join("mcp-memory.json")
}

/// A file that exists but cannot be read is an error, never an empty list, so
/// saving can not replace notes with nothing.
fn load(path: &Path) -> Result<File, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("the saved notes could not be read: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(File::default()),
        Err(error) => Err(format!("the saved notes could not be read: {error}")),
    }
}

fn save(path: &Path, file: &File) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(file).map_err(|error| error.to_string())?;
    write_owner_only_atomic(path, &bytes).map_err(|error| error.to_string())
}

/// Save a note. A note with the same title on the same database is replaced.
pub fn remember(
    path: &Path,
    connection: Uuid,
    database: &str,
    title: &str,
    text: &str,
    author: Author,
) -> Result<Note, String> {
    let (title, text) = (title.trim(), text.trim());
    if title.is_empty() || text.is_empty() {
        return Err("a note needs a title and some text".into());
    }
    if title.chars().count() > MAX_TITLE_CHARS || text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!(
            "keep the title under {MAX_TITLE_CHARS} characters and the text under {MAX_TEXT_CHARS}"
        ));
    }
    let mut file = load(path)?;
    file.notes.retain(|note| {
        !(note.connection == connection
            && note.database.eq_ignore_ascii_case(database)
            && note.title.eq_ignore_ascii_case(title)
            && author.sees(note))
    });
    if file.notes.len() >= MAX_NOTES {
        return Err(format!("{MAX_NOTES} notes are saved; forget some first"));
    }
    let note = Note {
        id: Uuid::new_v4(),
        connection,
        database: database.to_string(),
        title: title.to_string(),
        text: text.to_string(),
        saved_at: Utc::now(),
        agent_key: author.key(),
    };
    file.notes.push(note.clone());
    save(path, &file)?;
    Ok(note)
}

/// Notes for one database, newest first, optionally only those mentioning a
/// word of `about`.
pub fn recall(
    path: &Path,
    connection: Uuid,
    database: &str,
    about: Option<&str>,
    author: Author,
) -> Result<Vec<Note>, String> {
    let about = about.map(str::to_lowercase);
    let mut notes: Vec<Note> = load(path)?
        .notes
        .into_iter()
        .filter(|note| {
            note.connection == connection
                && note.database.eq_ignore_ascii_case(database)
                && author.sees(note)
        })
        .filter(|note| {
            about.as_deref().is_none_or(|about| {
                let body = format!("{} {}", note.title, note.text).to_lowercase();
                about.split_whitespace().any(|word| body.contains(word))
            })
        })
        .collect();
    notes.sort_by_key(|note| std::cmp::Reverse(note.saved_at));
    Ok(notes)
}

/// Remove one note. Only notes on `connection` can be removed.
pub fn forget(path: &Path, connection: Uuid, id: Uuid, author: Author) -> Result<bool, String> {
    let mut file = load(path)?;
    let before = file.notes.len();
    file.notes
        .retain(|note| !(note.id == id && note.connection == connection && author.sees(note)));
    if file.notes.len() == before {
        return Ok(false);
    }
    save(path, &file)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANY: Author = Author::Any(None);

    #[test]
    fn notes_are_kept_per_database_and_replaced_by_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.json");
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        remember(&path, a, "shop", "Churned", "no order in 90 days", ANY).unwrap();
        remember(&path, a, "shop", "churned", "no order in 60 days", ANY).unwrap();
        remember(&path, b, "shop", "Churned", "other server", ANY).unwrap();
        let notes = recall(&path, a, "SHOP", None, ANY).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].text, "no order in 60 days");
        assert!(recall(&path, a, "other", None, ANY).unwrap().is_empty());
        assert!(
            recall(&path, a, "shop", Some("refund"), ANY)
                .unwrap()
                .is_empty()
        );

        assert!(!forget(&path, b, notes[0].id, ANY).unwrap());
        assert!(forget(&path, a, notes[0].id, ANY).unwrap());
        assert_eq!(recall(&path, b, "shop", None, ANY).unwrap().len(), 1);
    }

    #[test]
    fn an_unreadable_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.json");
        std::fs::write(&path, "{broken").unwrap();
        assert!(remember(&path, Uuid::new_v4(), "", "t", "x", ANY).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{broken");
    }

    #[test]
    fn a_limited_key_neither_reads_nor_replaces_the_notes_of_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.json");
        let (connection, key) = (Uuid::new_v4(), Uuid::new_v4());
        let other = remember(&path, connection, "shop", "Pay", "see salaries", ANY).unwrap();
        let own = Author::Only(key);
        assert!(
            recall(&path, connection, "shop", None, own)
                .unwrap()
                .is_empty()
        );
        remember(&path, connection, "shop", "pay", "mine", own).unwrap();
        assert!(!forget(&path, connection, other.id, own).unwrap());
        assert_eq!(
            recall(&path, connection, "shop", None, own).unwrap().len(),
            1
        );
        assert_eq!(
            recall(&path, connection, "shop", None, ANY).unwrap().len(),
            2
        );
    }
}
