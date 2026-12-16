//! Atomic file writes, bounded file reads, and EPIPE-safe stdout output shared
//! across CLI commands.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

/// Generous upper bound for user-supplied JSON manifests, bundles, and configs.
pub(crate) const MAX_JSON_FILE_BYTES: u64 = 64 * 1024 * 1024;

const IO_BUF_CAPACITY: usize = 64 * 1024;
const MAX_TEMP_STEM_BYTES: usize = 32;
const MAX_TEMP_ATTEMPTS: usize = 16;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write to `path` via a unique sibling temp file in the same directory,
/// flushing and syncing before closing the handle and replacing `path`.
///
/// If `write_fn`, flushing, or renaming fails, the temp file is removed and
/// any existing file at `path` is left untouched.
pub(crate) fn write_atomic<F>(path: &Path, write_fn: F) -> Result<()>
where
    F: FnOnce(&mut BufWriter<File>) -> io::Result<()>,
{
    let (tmp_path, file) = create_sibling_temp_file(path)?;
    let mut guard = TempFileGuard::new(tmp_path.clone());

    {
        let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, file);
        write_fn(&mut writer).with_context(|| format!("failed to write {}", path.display()))?;
        writer
            .flush()
            .with_context(|| format!("failed to flush {}", path.display()))?;
        let file = writer
            .into_inner()
            .map_err(|err| err.into_error())
            .with_context(|| format!("failed to flush {}", path.display()))?;
        let _ = file.sync_all();
        // `file` is dropped here before rename so Windows does not reject
        // replacing the destination while a handle is open.
    }

    replace_file(&tmp_path, path)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    guard.disarm();
    Ok(())
}

/// Atomically write `bytes` to `path`.
pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic(path, |writer| writer.write_all(bytes))
}

/// Read a UTF-8 text file up to `max_bytes` bytes with clear file-path errors,
/// refusing oversized regular files up front and bounding streamed reads.
pub(crate) fn read_to_string_bounded(path: &Path, max_bytes: u64) -> Result<String> {
    let opened = File::open(path);
    // Windows refuses to open a directory at all ("Access is denied").
    if opened.is_err() && path.is_dir() {
        bail!("failed to read {}: path is a directory", path.display());
    }
    let file = opened.with_context(|| format!("failed to read {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    if metadata.is_dir() {
        bail!("failed to read {}: path is a directory", path.display());
    }
    if metadata.is_file() && metadata.len() > max_bytes {
        bail!(
            "failed to read {}: file is {} bytes, which exceeds the {max_bytes} byte limit",
            path.display(),
            metadata.len()
        );
    }

    let initial_cap = if metadata.is_file() {
        usize::try_from(metadata.len().min(max_bytes)).unwrap_or(0)
    } else {
        0
    };
    let mut bytes = Vec::with_capacity(initial_cap);
    let mut reader =
        BufReader::with_capacity(IO_BUF_CAPACITY, file.take(max_bytes.saturating_add(1)));
    reader
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if (bytes.len() as u64) > max_bytes {
        bail!(
            "failed to read {}: file exceeds the {max_bytes} byte limit",
            path.display()
        );
    }
    String::from_utf8(bytes).with_context(|| format!("{} is not valid UTF-8", path.display()))
}

/// Write `bytes` to locked stdout via a buffered writer with an explicit flush,
/// treating `BrokenPipe` (e.g. `| head`) as clean completion.
pub(crate) fn write_stdout_ignoring_broken_pipe(bytes: &[u8]) -> io::Result<()> {
    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    match writer.write_all(bytes).and_then(|()| writer.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

fn create_sibling_temp_file(dest: &Path) -> Result<(PathBuf, File)> {
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let candidate = unique_sibling_path(dest, "tmp");
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to create temporary file for {}", dest.display())
                });
            }
        }
    }
    bail!(
        "failed to create a unique temporary file for {}",
        dest.display()
    );
}

fn unique_sibling_path(dest: &Path, extension: &str) -> PathBuf {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = sanitized_stem(dest);
    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{stem}.{pid}.{seq}.{extension}"))
}

fn sanitized_stem(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let mut stem = String::with_capacity(raw.len().min(MAX_TEMP_STEM_BYTES));
    for ch in raw.chars() {
        let safe = if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            ch
        } else {
            '_'
        };
        if stem.len() >= MAX_TEMP_STEM_BYTES {
            break;
        }
        stem.push(safe);
    }
    if stem.is_empty() {
        stem.push_str("output");
    }
    stem
}

#[cfg(not(windows))]
fn replace_file(tmp_path: &Path, dest: &Path) -> io::Result<()> {
    std::fs::rename(tmp_path, dest)
}

#[cfg(windows)]
fn replace_file(tmp_path: &Path, dest: &Path) -> io::Result<()> {
    match std::fs::rename(tmp_path, dest) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !dest.exists() {
                return Err(first_err);
            }
            let backup = unique_sibling_path(dest, "bak");
            std::fs::rename(dest, &backup)?;
            match std::fs::rename(tmp_path, dest) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&backup);
                    Ok(())
                }
                Err(err) => {
                    let _ = std::fs::rename(&backup, dest);
                    Err(err)
                }
            }
        }
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_overwrites_in_place_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle.json");
        std::fs::write(&path, "original\n").unwrap();

        let previous = read_to_string_bounded(&path, 1024).unwrap();
        assert_eq!(previous.replace("\r\n", "\n"), "original\n");

        let updated = format!("{previous}updated\n");
        write_bytes_atomic(&path, updated.as_bytes()).unwrap();

        let after = read_to_string_bounded(&path, 1024).unwrap();
        assert_eq!(after.replace("\r\n", "\n"), "original\nupdated\n");

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["bundle.json"]);
    }

    #[test]
    fn write_atomic_failure_preserves_original_and_cleans_up_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target.json");
        std::fs::write(&path, "{\"keep\":true}\n").unwrap();

        let result = write_atomic(&path, |writer| {
            writer.write_all(b"partial corrupt output")?;
            Err(io::Error::other("simulated disk failure"))
        });
        assert!(result.is_err());

        let after = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\r\n", "\n");
        assert_eq!(after, "{\"keep\":true}\n");

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["target.json"]);
    }

    #[test]
    fn read_to_string_bounded_enforces_limit_with_path_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.json");
        std::fs::write(&path, "0123456789").unwrap();

        assert_eq!(read_to_string_bounded(&path, 10).unwrap(), "0123456789");
        let err = read_to_string_bounded(&path, 9).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("big.json"), "{msg}");
        assert!(msg.contains("9 byte limit"), "{msg}");
    }
}
