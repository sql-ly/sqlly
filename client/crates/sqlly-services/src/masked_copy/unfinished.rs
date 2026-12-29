//! The file a script is written into until it is complete. It can hold rows
//! the leak check has not looked at, so it must not stay behind: not after an
//! error, not when the app quits, and after a crash only until the next script
//! goes into the same folder.

use std::collections::BTreeSet;
use std::fs::{File, TryLockError};
use std::io::{Error, ErrorKind, Result, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use tempfile::NamedTempFile;

/// Ours alone, so another program's files are never touched.
const PREFIX: &str = ".sqlly-masked-copy-";

static HERE: Writing = Writing::new();

/// The unfinished files of this process.
struct Writing(Mutex<State>);

struct State {
    quitting: bool,
    paths: BTreeSet<PathBuf>,
}

impl Writing {
    const fn new() -> Self {
        Self(Mutex::new(State {
            quitting: false,
            paths: BTreeSet::new(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn quit(&self) {
        let mut state = self.state();
        state.quitting = true;
        for path in std::mem::take(&mut state.paths) {
            if let Err(error) = std::fs::remove_file(&path) {
                tracing::warn!(kind = ?error.kind(), "an unfinished masked copy script was not deleted");
            }
        }
    }

    fn owns(&self, name: &std::ffi::OsStr) -> bool {
        self.state()
            .paths
            .iter()
            .any(|path| path.file_name() == Some(name))
    }
}

/// Deletes the scripts that are still being written, without waiting for their
/// copies. Those end with an error, and no new script is started.
pub fn delete_unfinished_scripts() {
    HERE.quit();
}

pub(super) struct Unfinished {
    /// `None` only once it has its final name.
    file: Option<NamedTempFile>,
    writing: &'static Writing,
}

impl Unfinished {
    pub fn create_in(folder: &Path) -> Result<Self> {
        Self::create(folder, &HERE)
    }

    fn create(folder: &Path, writing: &'static Writing) -> Result<Self> {
        delete_leftovers(folder, writing);
        // Another copy that is starting may take the new file for a leftover
        // in the moment before it is locked. Then the next one is ours.
        for _ in 0..16 {
            let file = tempfile::Builder::new()
                .prefix(PREFIX)
                .tempfile_in(folder)?;
            if matches!(file.as_file().try_lock(), Err(TryLockError::WouldBlock))
                || std::fs::symlink_metadata(file.path()).is_err()
            {
                continue;
            }
            let mut state = writing.state();
            if state.quitting {
                return Err(quitting());
            }
            state.paths.insert(file.path().to_path_buf());
            drop(state);
            return Ok(Self {
                file: Some(file),
                writing,
            });
        }
        Err(Error::from(ErrorKind::WouldBlock))
    }

    pub fn finish(mut self, path: &Path) -> Result<()> {
        // Held across the rename, so quitting sees either name but no gap.
        let mut state = self.writing.state();
        let Some(file) = self.file.take() else {
            return Ok(());
        };
        if !state.paths.remove(file.path()) {
            return Err(quitting());
        }
        // Renamed while locked: before that, it could be taken for a leftover.
        let file = file.persist(path).map_err(|error| error.error)?;
        // Windows may release the lock of a closed file only later.
        let _ = file.unlock();
        Ok(())
    }
}

fn quitting() -> Error {
    Error::new(ErrorKind::Interrupted, "SQLly is quitting")
}

impl Write for Unfinished {
    fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        match &mut self.file {
            Some(file) => file.write(bytes),
            None => Err(ErrorKind::NotFound.into()),
        }
    }

    fn flush(&mut self) -> Result<()> {
        self.file.as_mut().map_or(Ok(()), Write::flush)
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            self.writing.state().paths.remove(file.path());
        }
    }
}

/// What a crash left in `folder`. A file somebody still writes is locked. When
/// that cannot be found out, for example on some network drives, it stays.
fn delete_leftovers(folder: &Path, writing: &Writing) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(PREFIX)
            // Does not follow links.
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
            // Some network drives lock per process, so ask here first.
            || writing.owns(&name)
        {
            continue;
        }
        let path = entry.path();
        let Ok(file) = File::options().read(true).write(true).open(&path) else {
            continue;
        };
        if file.try_lock().is_ok() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into())
            .collect();
        names.sort();
        names
    }

    fn process() -> &'static Writing {
        Box::leak(Box::new(Writing::new()))
    }

    #[test]
    fn a_leftover_goes_and_everything_else_stays() {
        let folder = tempfile::tempdir().expect("folder");
        let at = |name: &str| folder.path().join(name);
        for name in [
            ".sqlly-masked-copy-crashed",
            ".tmpAbCdEf",
            "sqlly-masked-copy-notes.sql",
        ] {
            std::fs::write(at(name), "rows").expect("write");
        }
        std::fs::create_dir(at(".sqlly-masked-copy-folder")).expect("folder");
        // Two processes: neither knows the other's list, only the lock.
        let other = Unfinished::create(folder.path(), process()).expect("other");
        let other_name = other.file.as_ref().expect("file").path().to_path_buf();
        assert!(!at(".sqlly-masked-copy-crashed").exists());

        let ours = Unfinished::create(folder.path(), process()).expect("ours");
        assert!(other_name.exists(), "still being written");
        drop((ours, other));
        assert_eq!(
            names(folder.path()),
            [
                ".sqlly-masked-copy-folder",
                ".tmpAbCdEf",
                "sqlly-masked-copy-notes.sql"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_left_alone() {
        let folder = tempfile::tempdir().expect("folder");
        let kept = folder.path().join("kept.sql");
        std::fs::write(&kept, "mine").expect("write");
        let link = folder.path().join(".sqlly-masked-copy-link");
        std::os::unix::fs::symlink(&kept, &link).expect("link");
        drop(Unfinished::create(folder.path(), process()).expect("create"));
        assert_eq!(std::fs::read_to_string(&link).expect("read"), "mine");
    }

    /// Also on Windows, where a locked file is renamed over an old one.
    #[test]
    fn a_finished_file_replaces_the_old_one_and_is_free() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("copy.sql");
        std::fs::write(&path, "old").expect("old");
        let mut file = Unfinished::create(folder.path(), process()).expect("create");
        file.write_all(b"new").expect("write");
        file.finish(&path).expect("finish");
        assert_eq!(names(folder.path()), ["copy.sql"]);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "new");
        let again = File::options().write(true).open(&path).expect("open");
        assert!(again.try_lock().is_ok());
    }

    #[test]
    fn quitting_deletes_what_is_still_written_and_nothing_else() {
        let folder = tempfile::tempdir().expect("folder");
        let app = process();
        let done = folder.path().join("done.sql");
        let first = Unfinished::create(folder.path(), app).expect("first");
        first.finish(&done).expect("finish");
        let mut running = Unfinished::create(folder.path(), app).expect("running");
        app.quit();
        assert_eq!(names(folder.path()), ["done.sql"]);

        // The copy goes on until the process ends, but leaves nothing.
        let _ = running.write_all(b"more rows");
        let late = folder.path().join("late.sql");
        assert!(running.finish(&late).is_err());
        assert!(Unfinished::create(folder.path(), app).is_err());
        assert_eq!(names(folder.path()), ["done.sql"]);
    }

    #[test]
    fn many_copies_can_start_in_one_folder_at_once() {
        let folder = tempfile::tempdir().expect("folder");
        std::thread::scope(|scope| {
            for n in 0..8 {
                let folder = folder.path();
                scope.spawn(move || {
                    let mut file = Unfinished::create(folder, process()).expect("create");
                    write!(file, "{n}").expect("write");
                    file.finish(&folder.join(format!("{n}.sql")))
                        .expect("finish");
                });
            }
        });
        for n in 0..8 {
            let text = std::fs::read_to_string(folder.path().join(format!("{n}.sql")));
            assert_eq!(text.expect("read"), n.to_string());
        }
        assert_eq!(names(folder.path()).len(), 8);
    }
}
