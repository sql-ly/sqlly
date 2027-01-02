//! The boards of this computer, in one file the app and `sqlly-cli` share.
//!
//! A change reads the file, applies, and replaces it in one step while it
//! holds a lock, so two windows, or the app and a scheduled command, never
//! lose each other's work. A file that is damaged or from a newer version is
//! reported and never replaced.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Board, BoardError, MAX_BOARDS, checked_name};

pub const FILE_NAME: &str = "boards.json";
const VERSION: u32 = 1;
const LOCK_WAIT: Duration = Duration::from_secs(3);

#[derive(Serialize, Deserialize)]
struct Stored {
    version: u32,
    #[serde(default)]
    boards: Vec<Board>,
    /// The files boards were made from, and as `file#tile` each tile, so
    /// every one is taken once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    imported: Vec<String>,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            version: VERSION,
            boards: Vec::new(),
            imported: Vec::new(),
        }
    }
}

/// Only the version, so a newer file is known as newer whatever else it holds.
#[derive(Deserialize)]
struct Versioned {
    version: u32,
}

#[derive(Clone, Debug)]
pub struct BoardStore {
    path: PathBuf,
}

impl BoardStore {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// `<data dir>/SQLLY/boards.json`, or the file `SQLLY_BOARDS_FILE` names.
    #[must_use]
    pub fn default_location() -> Self {
        if let Some(path) = std::env::var_os("SQLLY_BOARDS_FILE").filter(|p| !p.is_empty()) {
            return Self::new(PathBuf::from(path));
        }
        Self::new(
            dirs::data_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("SQLLY")
                .join(FILE_NAME),
        )
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<Stored, BoardError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Stored::default()),
            Err(e) => return Err(BoardError::Unreadable(e.to_string())),
        };
        let unreadable = |e: serde_json::Error| BoardError::Unreadable(e.to_string());
        let found: Versioned = serde_json::from_slice(&bytes).map_err(unreadable)?;
        if found.version > VERSION {
            return Err(BoardError::Newer);
        }
        serde_json::from_slice(&bytes).map_err(unreadable)
    }

    /// Every board, by name.
    pub fn list(&self) -> Result<Vec<Board>, BoardError> {
        let mut boards = self.read()?.boards;
        boards.sort_by_cached_key(|b| (b.name.to_lowercase(), b.id));
        Ok(boards)
    }

    pub fn get(&self, id: Uuid) -> Result<Board, BoardError> {
        self.read()?
            .boards
            .into_iter()
            .find(|b| b.id == id)
            .ok_or_else(|| BoardError::NoBoard(id.to_string()))
    }

    /// The board with this id or name. A name two connections share needs
    /// `connection` or the id.
    pub fn find(&self, text: &str, connection: Option<Uuid>) -> Result<Board, BoardError> {
        let boards = self.read()?.boards;
        let id = Uuid::parse_str(text.trim()).ok();
        let mut found: Vec<Board> = boards
            .into_iter()
            .filter(|b| match id {
                Some(id) => b.id == id,
                None => {
                    b.name.eq_ignore_ascii_case(text.trim())
                        && connection.is_none_or(|c| b.connection_id == Some(c))
                }
            })
            .collect();
        match found.len() {
            0 => Err(BoardError::NoBoard(text.to_string())),
            1 => Ok(found.remove(0)),
            _ => Err(BoardError::Ambiguous(text.to_string())),
        }
    }

    /// Add a board. Its name must be new for its connection.
    pub fn add(&self, mut board: Board) -> Result<Board, BoardError> {
        board.name = checked_name(&board.name)?;
        self.write(|stored| {
            if stored.boards.len() >= MAX_BOARDS {
                return Err(BoardError::Full);
            }
            name_is_free(&stored.boards, &board)?;
            stored.boards.push(board.clone());
            Ok(board)
        })
    }

    /// Change one board as it is on disk now.
    pub fn change<R>(
        &self,
        id: Uuid,
        change: impl FnOnce(&mut Board) -> Result<R, BoardError>,
    ) -> Result<(Board, R), BoardError> {
        self.write(|stored| {
            let at = stored
                .boards
                .iter()
                .position(|b| b.id == id)
                .ok_or_else(|| BoardError::NoBoard(id.to_string()))?;
            let mut board = stored.boards[at].clone();
            let result = change(&mut board)?;
            board.id = id;
            board.name = checked_name(&board.name)?;
            if !board.name.eq_ignore_ascii_case(&stored.boards[at].name) {
                name_is_free(&stored.boards, &board)?;
            }
            board.updated_at = Utc::now();
            board.revision += 1;
            stored.boards[at] = board.clone();
            Ok((board, result))
        })
    }

    pub fn delete(&self, id: Uuid) -> Result<(), BoardError> {
        self.write(|stored| {
            let before = stored.boards.len();
            stored.boards.retain(|b| b.id != id);
            if stored.boards.len() == before {
                return Err(BoardError::NoBoard(id.to_string()));
            }
            Ok(())
        })
    }

    /// Note when tiles were read. Not a change of the board, so its revision
    /// stays; a board or tile deleted meanwhile is not an error.
    pub fn note_reads(&self, id: Uuid, reads: &[(Uuid, DateTime<Utc>)]) -> Result<(), BoardError> {
        if reads.is_empty() {
            return Ok(());
        }
        self.write(|stored| {
            if let Some(board) = stored.boards.iter_mut().find(|b| b.id == id) {
                for (tile, at) in reads {
                    if let Some(tile) = board.tiles.iter_mut().find(|t| t.id == *tile) {
                        tile.last_read_at = Some(*at);
                    }
                }
            }
            Ok(())
        })
    }

    /// Whether [`Self::import`] already ran for `source` and took all of
    /// `tiles`.
    pub fn has_imported(&self, source: &str, tiles: &[Uuid]) -> Result<bool, BoardError> {
        let imported = self.read()?.imported;
        Ok(imported.iter().any(|s| s == source)
            && tiles.iter().all(|t| imported.contains(&taken(source, *t))))
    }

    /// Add `boards` made from another file. Each tile is taken once per
    /// `source`, so one deleted since does not come back. A name already in
    /// use gets a number. `false` when there was nothing new.
    pub fn import(&self, source: &str, boards: Vec<Board>) -> Result<bool, BoardError> {
        self.write(|stored| {
            let first = !stored.imported.iter().any(|s| s == source);
            let mut added = first;
            for mut board in boards {
                let had = stored.imported.len();
                board.tiles.retain(|tile| {
                    let mark = taken(source, tile.id);
                    let new = !stored.imported.contains(&mark);
                    if new {
                        stored.imported.push(mark);
                    }
                    new
                });
                if !first && stored.imported.len() == had {
                    continue;
                }
                added = true;
                let name = board.name.clone();
                let mut n = 2;
                while name_is_free(&stored.boards, &board).is_err() {
                    board.name = format!("{name} ({n})");
                    n += 1;
                }
                stored.boards.push(board);
            }
            if first {
                stored.imported.push(source.to_string());
            }
            Ok(added)
        })
    }

    /// Read, change and replace the file under its lock.
    fn write<R>(
        &self,
        change: impl FnOnce(&mut Stored) -> Result<R, BoardError>,
    ) -> Result<R, BoardError> {
        let unsaved = |e: std::io::Error| BoardError::Unsaved(e.to_string());
        let folder = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(folder).map_err(unsaved)?;
        let _lock = self.lock().map_err(unsaved)?;
        let mut stored = self.read()?;
        let result = change(&mut stored)?;
        stored.version = VERSION;
        let text =
            serde_json::to_vec_pretty(&stored).map_err(|e| BoardError::Unsaved(e.to_string()))?;
        // Named temporary files are readable by their owner only.
        let mut temp = tempfile::NamedTempFile::new_in(folder).map_err(unsaved)?;
        temp.write_all(&text).map_err(unsaved)?;
        temp.as_file().sync_all().map_err(unsaved)?;
        temp.persist(&self.path).map_err(|e| unsaved(e.error))?;
        Ok(result)
    }

    /// The lock is a file of its own: the boards file is replaced, and a lock
    /// on the old one would guard nothing.
    fn lock(&self) -> std::io::Result<File> {
        let mut path = self.path.clone().into_os_string();
        path.push(".lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(PathBuf::from(path))?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

fn taken(source: &str, tile: Uuid) -> String {
    format!("{source}#{tile}")
}

/// Names are per connection: two servers may both have a "Sales" board.
fn name_is_free(boards: &[Board], board: &Board) -> Result<(), BoardError> {
    let taken = boards.iter().any(|b| {
        b.id != board.id
            && b.connection_id == board.connection_id
            && b.name.eq_ignore_ascii_case(&board.name)
    });
    if taken {
        return Err(BoardError::NameTaken(board.name.clone()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &tempfile::TempDir) -> BoardStore {
        BoardStore::new(dir.path().join("in").join(FILE_NAME))
    }

    #[test]
    fn boards_are_kept_per_connection() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        assert_eq!(store.list().unwrap(), []);
        let (one, two) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let sales = store.add(Board::new(" Sales ", Some(one), "a")).unwrap();
        assert_eq!(sales.name, "Sales");
        assert_eq!(
            store.add(Board::new("sales", Some(one), "a")),
            Err(BoardError::NameTaken("sales".into()))
        );
        store.add(Board::new("Sales", Some(two), "b")).unwrap();
        assert_eq!(
            store.find("sales", None),
            Err(BoardError::Ambiguous("sales".into()))
        );
        assert_eq!(store.find("SALES", Some(one)).unwrap().id, sales.id);
        assert_eq!(store.find(&sales.id.to_string(), None).unwrap(), sales);
    }

    #[test]
    fn a_change_that_fails_leaves_the_file_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let board = store.add(Board::new("a", None, "c")).unwrap();
        store.add(Board::new("b", None, "c")).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        let renamed = store.change(board.id, |b| {
            b.name = "B".into();
            Ok(())
        });
        assert_eq!(renamed.unwrap_err(), BoardError::NameTaken("B".into()));
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        let (changed, ()) = store
            .change(board.id, |b| {
                b.name = "A".into();
                Ok(())
            })
            .unwrap();
        assert_eq!((changed.name.as_str(), changed.revision), ("A", 1));
    }

    #[test]
    fn a_damaged_or_newer_file_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = BoardStore::new(dir.path().join(FILE_NAME));
        for (text, newer) in [
            ("{\"version\":1,\"boards\":[{", false),
            ("{\"version\":99,\"boards\":\"other\"}", true),
        ] {
            std::fs::write(store.path(), text).unwrap();
            let error = store.add(Board::new("a", None, "c")).unwrap_err();
            assert_eq!(error == BoardError::Newer, newer, "{error}");
            assert!(store.list().is_err());
            assert_eq!(std::fs::read_to_string(store.path()).unwrap(), text);
        }
    }

    #[test]
    fn writers_at_the_same_time_lose_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        std::thread::scope(|scope| {
            for writer in 0..4 {
                let store = store.clone();
                scope.spawn(move || {
                    for n in 0..5 {
                        let name = format!("{writer}-{n}");
                        store.add(Board::new(name, None, "c")).unwrap();
                    }
                });
            }
        });
        assert_eq!(store.list().unwrap().len(), 20);
    }

    #[test]
    fn an_import_happens_once_and_keeps_both_boards_of_one_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        store.add(Board::new("Saved charts", None, "c")).unwrap();
        let old = || vec![Board::new("Saved charts", None, "c")];
        assert!(store.import("saved-charts.json", old()).unwrap());
        assert!(!store.import("saved-charts.json", old()).unwrap());
        assert!(store.has_imported("saved-charts.json", &[]).unwrap());
        let names: Vec<String> = store.list().unwrap().into_iter().map(|b| b.name).collect();
        assert_eq!(names, ["Saved charts", "Saved charts (2)"]);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_can_read_the_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        store.add(Board::new("a", None, "c")).unwrap();
        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
