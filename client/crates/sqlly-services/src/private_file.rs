//! Files only this user may read, written whole or not at all.

use std::io::{Error, ErrorKind, Result, Write as _};
use std::path::{Path, PathBuf};

/// Writes beside `path` and renames, so a failed write leaves what was there and nothing else.
/// Without `replace`, a file that is already there is an error.
pub fn write_private(path: &Path, contents: &[u8], replace: bool) -> Result<()> {
    if !replace && path.exists() {
        return Err(ErrorKind::AlreadyExists.into());
    }
    let temporary = temporary_beside(path)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let written = options
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(contents)?;
            file.sync_all()
        })
        .and_then(|()| patiently(path, || std::fs::rename(&temporary, path)));
    if written.is_err() {
        let _ = remove_file(&temporary);
    }
    #[cfg(unix)]
    if written.is_ok()
        && let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(dir) = std::fs::File::open(dir)
    {
        // Persists the rename itself; the contents already are.
        let _ = dir.sync_all();
    }
    written
}

/// Where `path` is written until it is complete.
pub(crate) fn temporary_beside(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "this is not a file name"))?;
    Ok(path.with_file_name(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        uuid::Uuid::new_v4()
    )))
}

pub fn remove_file(path: &Path) -> Result<()> {
    patiently(path, || std::fs::remove_file(path))
}

pub fn remove_dir_all(path: &Path) -> Result<()> {
    patiently(path, || std::fs::remove_dir_all(path))
}

/// Tries again for about half a second while another program has `path` open.
fn patiently(path: &Path, mut step: impl FnMut() -> Result<()>) -> Result<()> {
    let mut step = || {
        #[cfg(test)]
        scanner::step()?;
        step()
    };
    for wait in [10, 20, 40, 80, 160, 240] {
        match step() {
            Err(e) if is_in_use(&e) && !is_read_only(path) => {
                std::thread::sleep(std::time::Duration::from_millis(wait));
            }
            done => return done,
        }
    }
    step()
}

/// On Windows a file cannot be replaced or removed while a virus scanner or a backup has it open.
fn is_in_use(error: &Error) -> bool {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    cfg!(any(windows, test))
        && matches!(
            error.raw_os_error(),
            Some(ACCESS_DENIED | SHARING_VIOLATION)
        )
}

/// Windows refuses to touch such a file with the same error, however long one waits.
fn is_read_only(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.permissions().readonly())
}

/// Stands in for a virus scanner that has a file open, on every system.
#[cfg(test)]
pub(crate) mod scanner {
    use std::cell::Cell;

    thread_local!(static REFUSALS: Cell<u32> = const { Cell::new(0) });

    /// This thread's next renames and removals are refused so many times.
    pub fn refuses(times: u32) {
        REFUSALS.set(times);
    }

    pub(super) fn step() -> std::io::Result<()> {
        const SHARING_VIOLATION: i32 = 32;
        match REFUSALS.get() {
            0 => Ok(()),
            left => {
                REFUSALS.set(left - 1);
                Err(std::io::Error::from_raw_os_error(SHARING_VIOLATION))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_a_scanner_has_open_is_replaced_a_moment_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.csv");
        write_private(&path, b"old", false).unwrap();
        scanner::refuses(3);
        write_private(&path, b"new", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        scanner::refuses(3);
        remove_file(&path).unwrap();
        assert!(names(dir.path()).is_empty());
    }

    /// The scanner lets go only after the write was given up, and then of the temporary file.
    #[test]
    fn a_write_that_fails_leaves_the_old_file_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.csv");
        write_private(&path, b"old", false).unwrap();
        scanner::refuses(9);
        let begun = std::time::Instant::now();
        assert!(write_private(&path, b"new", true).is_err());
        assert!(begun.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(names(dir.path()), ["a.csv"]);
        scanner::refuses(0);
    }

    #[test]
    fn a_file_that_is_there_is_only_replaced_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.csv");
        write_private(&path, b"old", false).unwrap();
        let refused = write_private(&path, b"new", false).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
    }

    /// The real thing: a file open without permission to replace it.
    #[cfg(windows)]
    #[test]
    fn windows_replaces_a_file_once_its_reader_is_done() {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.csv");
        write_private(&path, b"old", false).unwrap();
        let open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(open);
        });
        write_private(&path, b"new", true).unwrap();
        reader.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(names(dir.path()), ["a.csv"]);
    }
}
