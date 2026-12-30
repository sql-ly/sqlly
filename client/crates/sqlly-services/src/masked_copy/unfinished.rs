//! The file a script is written into until it is complete. It can hold rows
//! the leak check has not looked at, so it must not stay behind: not after an
//! error, not when the app quits, and after a crash only until the next script
//! goes into the same folder. [`StagedFile`] decides where it is: beside the
//! target, or in the temp folder where nothing else may be created there. Once
//! complete and checked it is an export like any other: quitting waits for its
//! copy over the target ([`safe_output::finish_copies`]).

use std::collections::BTreeMap;
use std::fs::{File, TryLockError};
use std::io::{Error, ErrorKind, Result, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::safe_output::{self, CommitError, StagedFile};

/// Ours alone, so another program's files are never touched.
const PREFIX: &str = ".sqlly-masked-copy-";

static HERE: Writing = Writing::new();

/// The unfinished files of this process.
struct Writing(Mutex<State>);

struct State {
    quitting: bool,
    /// With the empty file that keeps the chosen name free, if there is one.
    paths: BTreeMap<PathBuf, Option<PathBuf>>,
}

impl Writing {
    const fn new() -> Self {
        Self(Mutex::new(State {
            quitting: false,
            paths: BTreeMap::new(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn quit(&self) {
        let mut state = self.state();
        state.quitting = true;
        for (path, placeholder) in std::mem::take(&mut state.paths) {
            if let Some(path) = placeholder
                && std::fs::metadata(&path).is_ok_and(|meta| meta.len() == 0)
            {
                let _ = std::fs::remove_file(path);
            }
            if let Err(error) = std::fs::remove_file(&path) {
                tracing::warn!(kind = ?error.kind(), "an unfinished masked copy script was not deleted");
            }
        }
    }

    fn owns(&self, name: &std::ffi::OsStr) -> bool {
        self.state()
            .paths
            .keys()
            .any(|path| path.file_name() == Some(name))
    }
}

/// Deletes the scripts that are still being written, without waiting for their
/// copies. Those end with an error, and no new script is started.
pub fn delete_unfinished_scripts() {
    HERE.quit();
}

pub(super) struct Unfinished {
    /// Both `None` only once it has its final name. The handle has the lock.
    file: Option<File>,
    staged: Option<StagedFile>,
    writing: &'static Writing,
}

impl Unfinished {
    pub fn create(target: &Path) -> Result<Self> {
        Self::create_among(target, &HERE)
    }

    fn create_among(target: &Path, writing: &'static Writing) -> Result<Self> {
        if let Some(target) = safe_output::regular_target(target)? {
            let folder = match target.parent() {
                Some(folder) if !folder.as_os_str().is_empty() => folder,
                _ => Path::new("."),
            };
            delete_leftovers(folder, writing);
            delete_leftovers(&std::env::temp_dir(), writing);
        }
        // Another copy that is starting may take the new file for a leftover
        // in the moment before it is locked. Then the next one is ours.
        for _ in 0..16 {
            let staged = StagedFile::create_private(target, PREFIX)?;
            if staged.is_direct() {
                // A pipe or device: nothing to lock, and nothing to delete.
                return Ok(Self {
                    file: Some(staged.open()?),
                    staged: Some(staged),
                    writing,
                });
            }
            let file = match staged.open() {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if matches!(file.try_lock(), Err(TryLockError::WouldBlock))
                || std::fs::symlink_metadata(staged.path()).is_err()
            {
                continue;
            }
            let mut state = writing.state();
            if state.quitting {
                return Err(quitting());
            }
            state.paths.insert(
                staged.path().to_path_buf(),
                staged.placeholder().map(Path::to_path_buf),
            );
            drop(state);
            return Ok(Self {
                file: Some(file),
                staged: Some(staged),
                writing,
            });
        }
        Err(Error::from(ErrorKind::WouldBlock))
    }

    /// The script is complete and checked: give it its name.
    pub fn finish(mut self) -> std::result::Result<PathBuf, CommitError> {
        let (Some(mut file), Some(staged)) = (self.file.take(), self.staged.take()) else {
            return Err(CommitError::Io(ErrorKind::NotFound.into()));
        };
        if staged.is_direct() {
            return staged.commit();
        }
        // Can take a while, and quitting must not have to wait for it.
        let synced = safe_output::sync(&file);
        let mut state = self.writing.state();
        if state.paths.remove(staged.path()).is_none() {
            drop(state);
            // Windows deletes no open file for good.
            drop(file);
            return Err(CommitError::Io(quitting()));
        }
        // Held across a rename, so quitting sees either name but no gap. A
        // copy can take long; `finish_copies` looks after that one.
        let held = staged.is_beside().then_some(state);
        // While locked: before that, it could be taken for a leftover.
        let done = staged.commit_locked(&mut file, synced);
        drop(held);
        // Windows may release the lock of a closed file only later.
        let _ = file.unlock();
        done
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
        // Closed before it is deleted, and off the list only after that.
        self.file = None;
        if let Some(staged) = self.staged.take() {
            let path = staged.path().to_path_buf();
            drop(staged);
            self.writing.state().paths.remove(&path);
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
            // Complete, but it could not be renamed.
            || safe_output::is_read_only(&entry.path())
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

    fn start(folder: &Path, writing: &'static Writing) -> Result<Unfinished> {
        Unfinished::create_among(&folder.join("copy.sql"), writing)
    }

    fn hidden(file: &Unfinished) -> PathBuf {
        file.staged.as_ref().expect("staged").path().to_path_buf()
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
        let other = start(folder.path(), process()).expect("other");
        let other_name = hidden(&other);
        assert!(!at(".sqlly-masked-copy-crashed").exists());

        let ours = start(folder.path(), process()).expect("ours");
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

    #[test]
    fn a_complete_script_that_could_not_be_renamed_stays() {
        let folder = tempfile::tempdir().expect("folder");
        let whole = folder.path().join(".sqlly-masked-copy-whole");
        std::fs::write(&whole, "masked").expect("write");
        let before = std::fs::metadata(&whole).expect("meta").permissions();
        let mut shut = before.clone();
        shut.set_readonly(true);
        std::fs::set_permissions(&whole, shut).expect("protect");
        drop(start(folder.path(), process()).expect("create"));
        assert!(whole.exists());
        std::fs::set_permissions(&whole, before).expect("unprotect");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_left_alone() {
        let folder = tempfile::tempdir().expect("folder");
        let kept = folder.path().join("kept.sql");
        std::fs::write(&kept, "mine").expect("write");
        let link = folder.path().join(".sqlly-masked-copy-link");
        std::os::unix::fs::symlink(&kept, &link).expect("link");
        drop(start(folder.path(), process()).expect("create"));
        assert_eq!(std::fs::read_to_string(&link).expect("read"), "mine");
    }

    /// Also on Windows, where a locked file is renamed over an old one.
    #[test]
    fn a_finished_file_replaces_the_old_one_and_is_free() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("copy.sql");
        std::fs::write(&path, "old").expect("old");
        let mut file = start(folder.path(), process()).expect("create");
        file.write_all(b"new").expect("write");
        assert_eq!(file.finish().expect("finish"), path);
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
        let first = Unfinished::create_among(&done, app).expect("first");
        first.finish().expect("finish");
        let mut running = start(folder.path(), app).expect("running");
        app.quit();
        assert_eq!(names(folder.path()), ["done.sql"]);

        // The copy goes on until the process ends, but leaves nothing.
        let _ = running.write_all(b"more rows");
        assert!(running.finish().is_err());
        assert!(start(folder.path(), app).is_err());
        assert_eq!(names(folder.path()), ["done.sql"]);
    }

    #[test]
    fn many_copies_can_start_in_one_folder_at_once() {
        let folder = tempfile::tempdir().expect("folder");
        std::thread::scope(|scope| {
            for n in 0..8 {
                let folder = folder.path();
                scope.spawn(move || {
                    let path = folder.join(format!("{n}.sql"));
                    let mut file = Unfinished::create_among(&path, process()).expect("create");
                    write!(file, "{n}").expect("write");
                    file.finish().expect("finish");
                });
            }
        });
        for n in 0..8 {
            let text = std::fs::read_to_string(folder.path().join(format!("{n}.sql")));
            assert_eq!(text.expect("read"), n.to_string());
        }
        assert_eq!(names(folder.path()).len(), 8);
    }

    /// Where only the chosen file may be written, the script waits in the temp
    /// folder. Quitting and the next script after a crash find it there too.
    #[cfg(unix)]
    #[test]
    fn the_file_in_the_temp_folder_does_not_stay_either() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("copy.sql");
        let set = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
        };
        let mode =
            |path: &Path| std::fs::metadata(path).expect("meta").permissions().mode() & 0o777;
        std::fs::write(&path, "old").expect("old");
        set(&path, 0o600);
        set(folder.path(), 0o555);
        // Root may write anywhere.
        let root = File::create(folder.path().join("probe")).is_ok();
        if !root {
            let app = process();
            let mut running = start(folder.path(), app).expect("running");
            running.write_all(b"rows").expect("write");
            let waiting = hidden(&running);
            assert_eq!(waiting.parent(), Some(&*std::env::temp_dir()));
            assert_eq!(mode(&waiting), 0o600);

            // Another process leaves it alone while it is written.
            let mut other = start(folder.path(), process()).expect("other");
            assert!(waiting.exists());
            app.quit();
            assert!(!waiting.exists());
            assert!(running.finish().is_err());
            assert_eq!(std::fs::read_to_string(&path).expect("read"), "old");

            // A crash.
            let crashed = std::env::temp_dir().join(format!("{PREFIX}{}", uuid::Uuid::new_v4()));
            std::fs::write(&crashed, "rows").expect("write");
            drop(start(folder.path(), process()).expect("next"));
            assert!(!crashed.exists());

            other.write_all(b"new").expect("write");
            let waiting = hidden(&other);
            other.finish().expect("finish");
            assert!(!waiting.exists());
            assert_eq!(std::fs::read_to_string(&path).expect("read"), "new");
            assert_eq!(mode(&path), 0o600);
        }
        set(folder.path(), 0o755);
    }

    /// The empty file that keeps the name goes as well.
    #[test]
    fn quitting_deletes_the_placeholder_but_no_file_with_content() {
        let folder = tempfile::tempdir().expect("folder");
        let at = |name: &str| folder.path().join(name);
        let app = process();
        for (name, text) in [
            ("empty.sql", ""),
            ("full.sql", "rows"),
            ("a", "x"),
            ("b", "x"),
        ] {
            std::fs::write(at(name), text).expect("write");
        }
        let mut state = app.state();
        state.paths.insert(at("a"), Some(at("empty.sql")));
        state.paths.insert(at("b"), Some(at("full.sql")));
        drop(state);
        app.quit();
        assert_eq!(names(folder.path()), ["full.sql"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_stays_and_a_new_script_is_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().expect("folder");
        let real = folder.path().join("real");
        std::fs::create_dir(&real).expect("folder");
        std::fs::write(real.join(".sqlly-masked-copy-crashed"), "rows").expect("write");
        let link = folder.path().join("copy.sql");
        std::os::unix::fs::symlink(real.join("a.sql"), &link).expect("link");
        let mut file = start(folder.path(), process()).expect("create");
        assert_eq!(names(&real).len(), 1, "the leftover is gone");
        file.write_all(b"new").expect("write");
        file.finish().expect("finish");
        assert!(link.is_symlink());
        assert_eq!(names(&real), ["a.sql"]);
        let mode = std::fs::metadata(&link).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
