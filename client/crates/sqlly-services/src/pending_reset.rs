//! The note that "Clear all data" leaves for the next start of the app, which
//! deletes everything once more. Only the app deletes; every other program
//! must not save anything until then, because it would be lost.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What the marker says while a second cleanup is due. Earlier versions wrote
/// the same.
pub const PENDING: &[u8] = b"reset pending";
/// What it says when that cleanup is over and the marker could not be removed.
pub const DONE: &[u8] = b"reset done";

/// What other programs answer instead of saving something.
pub const REFUSAL: &str = "nothing was saved: Clear all data is not finished yet, and SQLLY would delete it. Open SQLLY once and try again";

/// Beside SQLLY's own folder, which goes as a whole.
pub fn marker_in(data: &Path) -> PathBuf {
    data.join(".sqlly-reset-pending")
}

pub fn marker() -> PathBuf {
    marker_in(&dirs::data_dir().unwrap_or_else(std::env::temp_dir))
}

/// Whether the next start of the app deletes everything. It deletes nothing
/// for a marker that it cannot read.
pub fn is_pending(marker: &Path) -> bool {
    std::fs::read(marker).is_ok_and(|text| text == PENDING)
}

/// When the marker was written, whatever it says. `None` without a marker; one
/// that cannot be looked at counts as new.
pub fn written(marker: &Path) -> Option<SystemTime> {
    match std::fs::symlink_metadata(marker).and_then(|found| found.modified()) {
        Ok(time) => Some(time),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(SystemTime::now()),
    }
}

/// Fails while a cleanup is due. For programs that stay open, before they save
/// something that someone asked them to keep.
pub fn may_save() -> Result<(), String> {
    if is_pending(&marker()) {
        return Err(REFUSAL.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_cleanup_that_is_due_counts() {
        let temp = tempfile::tempdir().unwrap();
        let marker = marker_in(temp.path());
        assert!(!is_pending(&marker));
        assert_eq!(written(&marker), None);
        for (text, pending) in [(PENDING, true), (DONE, false), (b"".as_slice(), false)] {
            std::fs::write(&marker, text).unwrap();
            assert_eq!(is_pending(&marker), pending);
            assert!(written(&marker).is_some());
        }
    }
}
