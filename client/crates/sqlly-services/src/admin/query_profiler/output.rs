//! Writing a capture to disk. Statement text can hold passwords and tokens,
//! so only the user may read the file.

use std::io::Write as _;
use std::path::{Path, PathBuf};

/// A capture's file, opened before there is anything to put in it: a place
/// that cannot be written is found out before the capture, not after it. The
/// old file, if any, stays until the new one is whole.
pub struct CaptureOutput {
    path: PathBuf,
    target: Target,
}

enum Target {
    /// Written beside `path` and moved over it. Owner-only from the start.
    Beside(tempfile::NamedTempFile),
    /// A device or pipe, such as `/dev/stdout`.
    Direct(std::fs::File),
}

impl CaptureOutput {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let target = match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::IsADirectory,
                    "it is a folder",
                ));
            }
            Ok(meta) if !meta.is_file() => {
                Target::Direct(std::fs::OpenOptions::new().write(true).open(path)?)
            }
            _ => {
                let folder = match path.parent() {
                    Some(folder) if !folder.as_os_str().is_empty() => folder,
                    _ => Path::new("."),
                };
                Target::Beside(
                    tempfile::Builder::new()
                        .prefix(".sqlly-capture-")
                        .tempfile_in(folder)?,
                )
            }
        };
        Ok(Self {
            path: path.to_path_buf(),
            target,
        })
    }

    pub fn write(self, body: &[u8]) -> std::io::Result<()> {
        match self.target {
            Target::Beside(mut file) => {
                file.write_all(body)?;
                file.as_file().sync_all()?;
                file.persist(&self.path).map_err(|error| error.error)?;
                Ok(())
            }
            Target::Direct(mut file) => file.write_all(body),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_file_is_owner_only_and_replaces_the_old_one_at_the_end() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("c.json");
        std::fs::write(&path, "old").unwrap();
        let output = CaptureOutput::open(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        output.write(b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Not writing leaves nothing behind.
        drop(CaptureOutput::open(&path).unwrap());
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_place_that_cannot_be_written_is_found_when_opening() {
        let folder = tempfile::tempdir().unwrap();
        assert!(CaptureOutput::open(folder.path()).is_err());
        assert!(CaptureOutput::open(&folder.path().join("missing").join("c.json")).is_err());
    }
}
