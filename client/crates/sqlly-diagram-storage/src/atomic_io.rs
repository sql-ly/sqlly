//! Atomic file writes for exports (Spec §12: "Atomic file export via
//! temporary sibling + flush + rename as platform supports").
//!
//! [`atomic_write_file`] never modifies the destination in place. The bytes
//! go to a temporary file beside it — same directory, so the final step is a
//! same-filesystem rename — are flushed to disk, and only then does one
//! rename replace the destination. A reader therefore sees either the
//! previous complete file or the new one, never a half-written one, whatever
//! happens to the writer: a crash, a full disk or an I/O error leaves the
//! destination as it was and removes the temporary file.

use crate::error::{Result, StorageError};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// How many occupied temporary names one write steps over before giving up.
const MAX_TEMP_PROBES: u32 = 1_000;

/// Write `bytes` to `path` atomically: a temporary sibling, a flush, one
/// rename.
///
/// The destination is only ever replaced by a complete file. The bytes go to
/// a new temporary file in the same directory, are written and flushed to
/// disk, and that file is then renamed over `path` in a single step — so a
/// reader sees the old contents or the new ones, never a partial write, and
/// a crash, full disk or I/O error leaves whatever was at `path` untouched.
/// The temporary file is removed on every failure, so a failed export leaves
/// nothing behind.
///
/// The rename replaces an existing `path` (the new file carries the default
/// permissions of a fresh file, not the old file's). The parent directory
/// must already exist. Nothing is locked: concurrent writers to one `path`
/// each get their own temporary file and the last rename wins.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let (temp, file) = create_temp_sibling(path)?;
    // The temporary file exists from here on; every failure below removes
    // it again, so the directory never collects half-finished exports.
    let outcome = write_synced(file, bytes, &temp).and_then(|()| replace(&temp, path));
    if outcome.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    outcome
}

/// Create the temporary file the export is written to: `<name>.tmp` beside
/// the destination, stepping to `<name>.tmp-1`, `<name>.tmp-2`, … when that
/// name is taken (another export racing this one, or a leftover). The name
/// needs no randomness to be unique — `create_new` is an exclusive create —
/// so this works identically on every platform.
fn create_temp_sibling(path: &Path) -> Result<(PathBuf, File)> {
    let file_name = path.file_name().ok_or_else(|| {
        StorageError::Io(format!("{} has no file name to export to", path.display()))
    })?;
    for probe in 0..MAX_TEMP_PROBES {
        let mut candidate = OsString::from(file_name);
        candidate.push(if probe == 0 {
            ".tmp".to_owned()
        } else {
            format!(".tmp-{probe}")
        });
        let temp = path.with_file_name(candidate);
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(io_failure(
                    "could not create a temporary file beside",
                    path,
                    &error,
                ));
            }
        }
    }
    Err(StorageError::Io(format!(
        "{}: gave up after {MAX_TEMP_PROBES} occupied temporary names",
        path.display()
    )))
}

/// Write every byte, then flush it all the way to the disk. Without the
/// flush the rename could be reordered ahead of the data by the OS cache, so
/// a crash right after a "successful" export could leave an empty file where
/// the old one was.
fn write_synced(mut file: File, bytes: &[u8], temp: &Path) -> Result<()> {
    file.write_all(bytes)
        .map_err(|error| io_failure("could not write the export to", temp, &error))?;
    file.sync_all()
        .map_err(|error| io_failure("could not flush the export to disk", temp, &error))?;
    // Close before the rename: Windows objects to moving a file that is
    // still open without delete sharing, and the handle is done anyway.
    drop(file);
    Ok(())
}

/// Move the finished temporary file over the destination.
fn replace(temp: &Path, path: &Path) -> Result<()> {
    std::fs::rename(temp, path)
        .map_err(|error| io_failure("could not move the export over", path, &error))?;
    // The rename is atomic but not yet durable: it lives in a directory
    // entry. Flush the directory where the platform allows opening one for
    // that (POSIX); where it does not, the rename still stays atomic and
    // this is a no-op.
    if let Some(directory) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && let Ok(directory) = File::open(directory)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// A backend failure naming the file the operation was aimed at.
fn io_failure(what: &'static str, path: &Path, error: &std::io::Error) -> StorageError {
    StorageError::Io(format!("{} {}: {error}", what, path.display()))
}

#[cfg(test)]
mod tests {
    use super::atomic_write_file;
    use crate::error::StorageError;
    use crate::testing::TempDir;
    use std::path::PathBuf;
    use std::sync::Barrier;
    use std::thread;

    /// The directory's own entries, sorted, so assertions do not depend on
    /// the filesystem's ordering.
    fn entries(dir: &TempDir) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn writes_a_new_file_then_replaces_it() {
        let dir = TempDir::new("atomic");
        let path = dir.path().join("export.sqllydiagram");
        atomic_write_file(&path, b"first").expect("first write");
        assert_eq!(std::fs::read(&path).expect("read"), b"first");
        atomic_write_file(&path, b"second, longer").expect("second write");
        assert_eq!(std::fs::read(&path).expect("read"), b"second, longer");
    }

    #[test]
    fn leaves_no_temporary_file_behind() {
        let dir = TempDir::new("atomic-clean");
        let path = dir.path().join("export.sqllydiagram");
        atomic_write_file(&path, b"payload").expect("write");
        assert_eq!(entries(&dir), ["export.sqllydiagram"]);
    }

    #[test]
    fn bytes_are_written_verbatim() {
        let dir = TempDir::new("atomic-bytes");
        let path = dir.path().join("blob.bin");
        let bytes: Vec<u8> = (0..=255u8).chain(0..=255u8).collect();
        atomic_write_file(&path, &bytes).expect("write");
        assert_eq!(std::fs::read(&path).expect("read"), bytes);
    }

    #[test]
    fn writes_more_than_one_buffer_worth() {
        let dir = TempDir::new("atomic-large");
        let path = dir.path().join("big.bin");
        let bytes: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
        atomic_write_file(&path, &bytes).expect("write");
        let read = std::fs::read(&path).expect("read");
        assert_eq!(read.len(), bytes.len());
        assert_eq!(read, bytes);
    }

    #[test]
    fn a_failed_rename_keeps_the_destination_and_removes_the_temporary() {
        let dir = TempDir::new("atomic-fail");
        // A directory cannot be replaced by a file rename on any platform.
        let target = dir.path().join("occupied");
        std::fs::create_dir(&target).expect("create dir");
        match atomic_write_file(&target, b"never lands") {
            Err(StorageError::Io(reason)) => {
                assert!(!reason.is_empty());
            }
            other => panic!("expected an Io failure, got {other:?}"),
        }
        assert!(target.is_dir(), "the destination is left as it was");
        assert_eq!(entries(&dir), ["occupied"], "no temporary file survives");
    }

    #[test]
    fn a_missing_directory_is_reported_not_created() {
        let dir = TempDir::new("atomic-missing");
        let path = dir.path().join("no-such-dir").join("export.json");
        match atomic_write_file(&path, b"payload") {
            Err(StorageError::Io(_)) => {}
            other => panic!("expected an Io failure, got {other:?}"),
        }
        assert!(!dir.path().join("no-such-dir").exists());
    }

    #[test]
    fn an_occupied_temporary_name_is_stepped_over_not_reused() {
        let dir = TempDir::new("atomic-collision");
        let path = dir.path().join("export.json");
        let occupied = dir.path().join("export.json.tmp");
        std::fs::write(&occupied, b"not ours").expect("plant collision");
        atomic_write_file(&path, b"payload").expect("write");
        assert_eq!(std::fs::read(&path).expect("read"), b"payload");
        assert_eq!(
            std::fs::read(&occupied).expect("read"),
            b"not ours",
            "a file that merely sits on the preferred name is never touched"
        );
        assert_eq!(entries(&dir), ["export.json", "export.json.tmp"]);
    }

    #[test]
    fn a_path_without_a_file_name_is_refused() {
        let dir = TempDir::new("atomic-nameless");
        let weird = PathBuf::from(dir.path()).join("..");
        match atomic_write_file(&weird, b"payload") {
            Err(StorageError::Io(reason)) => {
                assert!(!reason.is_empty());
            }
            other => panic!("expected an Io failure, got {other:?}"),
        }
    }

    #[test]
    fn concurrent_writers_never_expose_a_torn_file() {
        const WRITERS: usize = 3;
        const ROUNDS: usize = 40;
        const SIZE: usize = 32 * 1024;
        let dir = TempDir::new("atomic-race");
        let target = std::sync::Arc::new(dir.path().join("shared.json"));
        // Every payload is one writer's byte repeated to the same length,
        // so a torn file would show up as a mixed or short read.
        let payload = |writer: u8| vec![writer; SIZE];
        let barrier = std::sync::Arc::new(Barrier::new(WRITERS));
        let handles: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let target = std::sync::Arc::clone(&target);
                let barrier = std::sync::Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..ROUNDS {
                        atomic_write_file(&target, &payload(writer as u8 + 1))
                            .expect("concurrent write");
                    }
                })
            })
            .collect();
        // Read while the writers race: every read that lands is a complete
        // file (a read may simply lose the race to the rename and fail).
        let mut reads = 0;
        while handles.iter().any(|handle| !handle.is_finished()) {
            if let Ok(contents) = std::fs::read(target.as_ref())
                && !contents.is_empty()
            {
                let first = contents[0];
                assert_eq!(contents, payload(first), "a reader saw a torn file");
                reads += 1;
            }
        }
        for handle in handles {
            handle.join().expect("writer thread");
        }
        assert!(reads > 0, "the reader must have observed the file");
        let final_contents = std::fs::read(target.as_ref()).expect("final read");
        let first = final_contents[0];
        assert_eq!(final_contents, payload(first), "the last writer wins whole");
        // Every temporary file was renamed away or removed.
        let leftovers: Vec<String> = entries(&dir)
            .into_iter()
            .filter(|name| name != "shared.json")
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }
}
