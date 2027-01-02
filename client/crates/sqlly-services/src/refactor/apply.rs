//! Writing the ticked edits to disk: all of them or none, never over a file
//! that changed after it was read, and with everything undo needs.

use std::io;
use std::path::{Path, PathBuf};

const BOM: &str = "\u{feff}";

/// A file as it was when the preview read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileText {
    pub path: PathBuf,
    bytes: Vec<u8>,
}

impl FileText {
    /// Read a file, or `None` when it is not UTF-8 text.
    pub fn read(path: &Path) -> io::Result<Option<Self>> {
        let bytes = std::fs::read(path)?;
        Ok(std::str::from_utf8(&bytes).is_ok().then(|| Self {
            path: path.to_path_buf(),
            bytes,
        }))
    }

    /// The text without a byte order mark. Line endings are as on disk.
    pub fn text(&self) -> &str {
        let text = std::str::from_utf8(&self.bytes).unwrap_or_default();
        text.strip_prefix(BOM).unwrap_or(text)
    }

    /// The change that gives this file `text`, keeping its byte order mark.
    pub fn with_text(&self, text: &str) -> FileChange {
        let marked = self.bytes.starts_with(BOM.as_bytes());
        let mut after = if marked {
            BOM.as_bytes().to_vec()
        } else {
            Vec::new()
        };
        after.extend_from_slice(text.as_bytes());
        FileChange {
            from: self.path.clone(),
            to: self.path.clone(),
            before: self.bytes.clone(),
            after,
        }
    }
}

/// One file's change: new content, a new path, or both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub from: PathBuf,
    pub to: PathBuf,
    before: Vec<u8>,
    after: Vec<u8>,
}

impl FileChange {
    #[must_use]
    pub fn renamed(mut self, to: PathBuf) -> Self {
        self.to = to;
        self
    }

    /// The change that takes this one back.
    #[must_use]
    pub fn reversed(self) -> Self {
        Self {
            from: self.to,
            to: self.from,
            before: self.after,
            after: self.before,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("changed on disk: {0:?}")]
    Changed(Vec<PathBuf>),
    #[error("already exists: {0:?}")]
    Exists(PathBuf),
    /// A write failed. `stuck` are the files that could not be put back.
    #[error("{path:?}: {error}")]
    Failed {
        path: PathBuf,
        error: io::Error,
        stuck: Vec<PathBuf>,
    },
}

/// Files whose content is no longer what the change starts from.
pub fn changed_since(changes: &[FileChange]) -> Vec<PathBuf> {
    changes
        .iter()
        .filter(|c| std::fs::read(&c.from).ok().as_deref() != Some(&c.before[..]))
        .map(|c| c.from.clone())
        .collect()
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Make every change, or put back what was done and say what failed. `write`
/// replaces one file's content in a single step.
pub fn apply_files(
    changes: &[FileChange],
    write: &dyn Fn(&Path, &[u8]) -> io::Result<()>,
) -> Result<(), ApplyError> {
    let changed = changed_since(changes);
    if !changed.is_empty() {
        return Err(ApplyError::Changed(changed));
    }
    for change in changes {
        // On a disk that ignores case, `Name.sql` already "exists" as
        // `name.sql`.
        if change.to != change.from && change.to.exists() && !same_file(&change.from, &change.to) {
            return Err(ApplyError::Exists(change.to.clone()));
        }
    }
    // Replacing a file goes around its own write protection.
    for change in changes {
        if std::fs::metadata(&change.from).is_ok_and(|m| m.permissions().readonly()) {
            return Err(ApplyError::Failed {
                path: change.from.clone(),
                error: io::ErrorKind::PermissionDenied.into(),
                stuck: Vec::new(),
            });
        }
    }
    for (index, change) in changes.iter().enumerate() {
        if let Err(error) = apply_one(change, write) {
            let stuck = changes[..=index]
                .iter()
                .rev()
                .filter(|done| !matches!(put_back(done, write), Ok(true)))
                .map(|done| done.from.clone())
                .collect();
            return Err(ApplyError::Failed {
                path: change.from.clone(),
                error,
                stuck,
            });
        }
    }
    Ok(())
}

fn apply_one(
    change: &FileChange,
    write: &dyn Fn(&Path, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    if change.after != change.before {
        if std::fs::read(&change.from)? != change.before {
            return Err(io::Error::other("changed on disk"));
        }
        write(&real(&change.from)?, &change.after)?;
    }
    if change.to != change.from {
        std::fs::rename(&change.from, &change.to)?;
    }
    Ok(())
}

/// Undo one change. `false` means someone else changed the file meanwhile;
/// their text stays.
fn put_back(
    change: &FileChange,
    write: &dyn Fn(&Path, &[u8]) -> io::Result<()>,
) -> io::Result<bool> {
    if change.to != change.from && !change.from.exists() {
        std::fs::rename(&change.to, &change.from)?;
    }
    let now = std::fs::read(&change.from)?;
    if now == change.before {
        return Ok(true);
    }
    if now != change.after {
        return Ok(false);
    }
    write(&real(&change.from)?, &change.before)?;
    Ok(true)
}

/// Where to write: a link stays a link, and the file it leads to changes.
fn real(path: &Path) -> io::Result<PathBuf> {
    if std::fs::symlink_metadata(path)?.is_symlink() {
        path.canonicalize()
    } else {
        Ok(path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
        std::fs::write(path, bytes)
    }

    fn file(dir: &Path, name: &str, text: &str) -> FileText {
        let path = dir.join(name);
        std::fs::write(&path, text).expect("write");
        FileText::read(&path).expect("read").expect("text")
    }

    #[test]
    fn line_endings_and_a_byte_order_mark_survive() {
        let dir = tempfile::tempdir().expect("dir");
        let a = file(dir.path(), "a.sql", "\u{feff}select a\r\nfrom b\r\n");
        assert_eq!(a.text(), "select a\r\nfrom b\r\n");
        let change = a.with_text("select c\r\nfrom b\r\n");
        apply_files(std::slice::from_ref(&change), &write).expect("apply");
        assert_eq!(
            std::fs::read(&a.path).expect("read"),
            "\u{feff}select c\r\nfrom b\r\n".as_bytes()
        );
    }

    #[test]
    fn a_file_changed_since_the_preview_stops_everything() {
        let dir = tempfile::tempdir().expect("dir");
        let a = file(dir.path(), "a.sql", "a");
        let b = file(dir.path(), "b.sql", "b");
        std::fs::write(&b.path, "someone else").expect("write");
        let error =
            apply_files(&[a.with_text("x"), b.with_text("y")], &write).expect_err("refused");
        assert!(matches!(error, ApplyError::Changed(paths) if paths == [b.path.clone()]));
        assert_eq!(std::fs::read(&a.path).expect("read"), b"a");
        assert_eq!(std::fs::read(&b.path).expect("read"), b"someone else");
    }

    #[test]
    fn a_failed_write_puts_the_others_back() {
        let dir = tempfile::tempdir().expect("dir");
        let a = file(dir.path(), "a.sql", "a");
        let b = file(dir.path(), "b.sql", "b");
        let moved = dir.path().join("c.sql");
        let changes = [a.with_text("x").renamed(moved.clone()), b.with_text("y")];
        let failing = |path: &Path, bytes: &[u8]| {
            if bytes == b"y" {
                return Err(io::Error::other("disk full"));
            }
            write(path, bytes)
        };
        let error = apply_files(&changes, &failing).expect_err("failed");
        assert!(matches!(error, ApplyError::Failed { stuck, .. } if stuck.is_empty()));
        assert_eq!(std::fs::read(&a.path).expect("read"), b"a");
        assert!(!moved.exists());
        assert_eq!(std::fs::read(&b.path).expect("read"), b"b");
    }

    #[test]
    fn a_failed_write_never_overwrites_someone_elses_edit() {
        let dir = tempfile::tempdir().expect("dir");
        let a = file(dir.path(), "a.sql", "a");
        let b = file(dir.path(), "b.sql", "b");
        let failing = |path: &Path, bytes: &[u8]| {
            if bytes == b"y" {
                write(&a.path, b"newer work")?;
                return Err(io::Error::other("disk full"));
            }
            write(path, bytes)
        };
        let error =
            apply_files(&[a.with_text("x"), b.with_text("y")], &failing).expect_err("failed");
        assert!(matches!(error, ApplyError::Failed { stuck, .. } if stuck == [a.path.clone()]));
        assert_eq!(std::fs::read(&a.path).expect("read"), b"newer work");
    }

    #[test]
    fn a_read_only_file_is_refused_before_anything_changes() {
        let dir = tempfile::tempdir().expect("dir");
        let a = file(dir.path(), "a.sql", "a");
        let b = file(dir.path(), "b.sql", "b");
        let before = std::fs::metadata(&b.path).expect("metadata").permissions();
        let mut locked = before.clone();
        locked.set_readonly(true);
        std::fs::set_permissions(&b.path, locked).expect("lock");
        let result = apply_files(&[a.with_text("x"), b.with_text("y")], &write);
        // Windows cannot delete a read-only file with the folder.
        std::fs::set_permissions(&b.path, before).expect("unlock");
        assert!(matches!(result, Err(ApplyError::Failed { path, .. }) if path == b.path));
        assert_eq!(std::fs::read(&a.path).expect("read"), b"a");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_stays_a_link() {
        let dir = tempfile::tempdir().expect("dir");
        let a = file(dir.path(), "a.sql", "a");
        let link = dir.path().join("link.sql");
        std::os::unix::fs::symlink(&a.path, &link).expect("link");
        let linked = FileText::read(&link).expect("read").expect("text");
        let replace = |path: &Path, bytes: &[u8]| {
            std::fs::remove_file(path)?;
            write(path, bytes)
        };
        apply_files(&[linked.with_text("x")], &replace).expect("apply");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("metadata")
                .is_symlink()
        );
        assert_eq!(std::fs::read(&a.path).expect("read"), b"x");
    }

    #[test]
    fn undo_restores_and_refuses_after_another_edit() {
        let dir = tempfile::tempdir().expect("dir");
        let a = file(dir.path(), "a.sql", "a");
        let moved = dir.path().join("b.sql");
        let change = a.with_text("x").renamed(moved.clone());
        apply_files(std::slice::from_ref(&change), &write).expect("apply");
        assert_eq!(std::fs::read(&moved).expect("read"), b"x");
        let undo = [change.reversed()];
        std::fs::write(&moved, "later work").expect("write");
        assert!(matches!(
            apply_files(&undo, &write),
            Err(ApplyError::Changed(_))
        ));
        std::fs::write(&moved, "x").expect("write");
        apply_files(&undo, &write).expect("undo");
        assert_eq!(std::fs::read(&a.path).expect("read"), b"a");
        assert!(!moved.exists());
    }

    #[test]
    fn a_rename_never_lands_on_another_file() {
        let dir = tempfile::tempdir().expect("dir");
        let a = file(dir.path(), "a.sql", "a");
        let b = file(dir.path(), "b.sql", "b");
        let change = a.with_text("a").renamed(b.path.clone());
        assert!(matches!(
            apply_files(&[change], &write),
            Err(ApplyError::Exists(_))
        ));
        assert_eq!(std::fs::read(&b.path).expect("read"), b"b");
    }
}
