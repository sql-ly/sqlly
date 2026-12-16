//! Buffered, bounded transfer I/O and atomic staging helpers.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{NEXT_TEMP_FILE_ID, invalid, io_error, path_error};
use crate::error::Result;

/// 256 KiB buffer for sequential file readers and writers.
pub(super) const TRANSFER_IO_BUFFER_BYTES: usize = 256 * 1024;

/// Maximum UTF-8 byte length of the destination stem embedded inside sibling
/// temporary file and staging directory names, leaving generous room for the
/// leading `.`, PID, sequence number and `.tmp` suffix below `NAME_MAX` (255).
const MAX_TEMP_STEM_BYTES: usize = 180;

pub(super) fn truncated_temp_stem(name: &str) -> &str {
    if name.len() <= MAX_TEMP_STEM_BYTES {
        return name;
    }
    let mut end = MAX_TEMP_STEM_BYTES;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

pub(super) struct WriterState {
    bytes: AtomicU64,
    exceeded: AtomicBool,
    aborted: AtomicBool,
}

impl WriterState {
    fn new() -> Self {
        Self {
            bytes: AtomicU64::new(0),
            exceeded: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(super) fn limit_exceeded(&self) -> bool {
        self.exceeded.load(Ordering::Relaxed)
    }
}

struct AbortableFile {
    file: File,
    state: Arc<WriterState>,
}

impl Write for AbortableFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.state.aborted.load(Ordering::Relaxed) {
            return Ok(buf.len());
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.state.aborted.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.file.flush()
    }
}

/// Buffered file sink enforcing a strict byte limit before bytes enter the
/// internal buffer. Dropping without calling [`Self::into_flushed_file`]
/// suppresses the implicit `BufWriter` flush so cancelled or over-limit
/// exports perform no unnecessary trailing writes before removal.
pub(super) struct BoundedBufWriter {
    inner: Option<BufWriter<AbortableFile>>,
    limit: u64,
    pub(super) state: Arc<WriterState>,
}

impl BoundedBufWriter {
    pub(super) fn new(file: File, limit: u64) -> Self {
        let state = Arc::new(WriterState::new());
        let abortable = AbortableFile {
            file,
            state: state.clone(),
        };
        Self {
            inner: Some(BufWriter::with_capacity(
                TRANSFER_IO_BUFFER_BYTES,
                abortable,
            )),
            limit,
            state,
        }
    }

    pub(super) fn into_flushed_file(mut self, path: &Path) -> Result<File> {
        let writer = self.inner.take().expect("bounded writer already consumed");
        let abortable = writer
            .into_inner()
            .map_err(|error| io_error("flush export", path.to_path_buf(), error.into_error()))?;
        Ok(abortable.file)
    }
}

impl Write for BoundedBufWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let current = self.state.bytes();
        let next = current.checked_add(buffer.len() as u64).ok_or_else(|| {
            self.state.exceeded.store(true, Ordering::Relaxed);
            std::io::Error::new(ErrorKind::WriteZero, "export byte limit overflow")
        })?;
        if next > self.limit {
            self.state.exceeded.store(true, Ordering::Relaxed);
            return Err(std::io::Error::new(
                ErrorKind::WriteZero,
                "export byte limit reached",
            ));
        }
        let writer = self.inner.as_mut().expect("bounded writer still open");
        writer.write_all(buffer)?;
        self.state.bytes.store(next, Ordering::Relaxed);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(writer) = self.inner.as_mut() {
            writer.flush()
        } else {
            Ok(())
        }
    }
}

impl Drop for BoundedBufWriter {
    fn drop(&mut self) {
        if self.inner.is_some() {
            self.state.aborted.store(true, Ordering::Relaxed);
            self.inner.take();
        }
    }
}

/// Hidden sibling file created exclusively next to the export destination.
/// Owns its open handle until handed to [`BoundedBufWriter`], syncs once and
/// closes the handle completely before publishing so Windows never rejects
/// `hard_link`/`rename`/`remove_file` with a sharing violation.
pub(super) struct TemporaryOutput {
    pub(super) path: PathBuf,
    file: Option<File>,
    persisted: bool,
}

impl TemporaryOutput {
    pub(super) fn create(destination: &Path) -> Result<Self> {
        let parent = destination.parent().expect("validated output parent");
        let raw_stem = destination
            .file_name()
            .expect("validated output filename")
            .to_string_lossy();
        let stem = truncated_temp_stem(&raw_stem);
        for _ in 0..128 {
            let id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".{stem}.{}.{}.tmp", std::process::id(), id));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        persisted: false,
                    });
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(source) => return Err(io_error("create temporary export", path, source)),
            }
        }
        Err(invalid(
            "path",
            "could not allocate a temporary export filename",
        ))
    }

    pub(super) fn take_file(&mut self) -> File {
        self.file
            .take()
            .expect("temporary output file already taken")
    }

    pub(super) fn persist_file(&mut self, file: File, destination: &Path) -> Result<()> {
        file.sync_all()
            .map_err(|source| io_error("sync export", self.path.clone(), source))?;
        // Close every handle to the temporary file before linking/renaming/removing.
        drop(file);
        drop(self.file.take());
        match fs::hard_link(&self.path, destination) {
            Ok(()) => {
                if let Err(source) = fs::remove_file(&self.path) {
                    let _ = fs::remove_file(destination);
                    return Err(io_error(
                        "remove temporary export",
                        self.path.clone(),
                        source,
                    ));
                }
                self.persisted = true;
                Ok(())
            }
            Err(error) if is_hard_link_unsupported(&error) => {
                if fs::symlink_metadata(destination).is_ok() {
                    return Err(path_error(
                        destination,
                        "the output already exists; exports never overwrite files",
                    ));
                }
                fs::rename(&self.path, destination).map_err(|source| {
                    io_error("publish export to", destination.to_path_buf(), source)
                })?;
                self.persisted = true;
                Ok(())
            }
            Err(source) => Err(io_error(
                "publish export to",
                destination.to_path_buf(),
                source,
            )),
        }
    }
}

impl Drop for TemporaryOutput {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.persisted {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn is_hard_link_unsupported(error: &std::io::Error) -> bool {
    if error.kind() == ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    {
        // FAT32 / exFAT return EPERM (1) for link(2) on Linux and macOS, which
        // std maps to ErrorKind::PermissionDenied rather than Unsupported.
        // EOPNOTSUPP / ENOTSUP / ENOSYS already map to ErrorKind::Unsupported.
        matches!(error.raw_os_error(), Some(1))
    }
    #[cfg(windows)]
    {
        // ERROR_INVALID_FUNCTION (1), ERROR_NOT_SUPPORTED (50).
        matches!(error.raw_os_error(), Some(1 | 50))
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// A hidden sibling directory a Lance dataset writer fills; removed unless it
/// is renamed onto the destination.
pub(super) struct StagingDirectory {
    pub(super) path: PathBuf,
    published: bool,
}

impl StagingDirectory {
    pub(super) fn reserve(destination: &Path) -> Result<Self> {
        let parent = destination.parent().expect("validated output parent");
        let raw_name = destination
            .file_name()
            .expect("validated output filename")
            .to_string_lossy();
        let name = truncated_temp_stem(&raw_name);
        for _ in 0..128 {
            let id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".{name}.{}.{}.tmp", std::process::id(), id));
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        published: false,
                    });
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(source) => return Err(io_error("create staging directory", path, source)),
            }
        }
        Err(invalid(
            "path",
            "could not allocate a staging directory name",
        ))
    }

    pub(super) fn publish(mut self, destination: &Path) -> Result<()> {
        if fs::symlink_metadata(destination).is_ok() {
            return Err(path_error(
                destination,
                "the output appeared while converting; nothing was overwritten",
            ));
        }
        fs::rename(&self.path, destination).map_err(|source| {
            io_error("publish converted dataset to", destination.into(), source)
        })?;
        self.published = true;
        Ok(())
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_stem_truncation_preserves_utf8_boundaries() {
        let ascii = "a".repeat(240);
        let truncated = truncated_temp_stem(&ascii);
        assert_eq!(truncated.len(), MAX_TEMP_STEM_BYTES);

        let multi = "é".repeat(120); // 240 UTF-8 bytes
        let truncated = truncated_temp_stem(&multi);
        assert!(truncated.len() <= MAX_TEMP_STEM_BYTES);
        assert!(std::str::from_utf8(truncated.as_bytes()).is_ok());
        assert_eq!(truncated.len() % 2, 0);

        let emoji = "🚀".repeat(60); // 240 UTF-8 bytes
        let truncated = truncated_temp_stem(&emoji);
        assert!(truncated.len() <= MAX_TEMP_STEM_BYTES);
        assert_eq!(truncated.len() % 4, 0);
    }

    #[test]
    fn temporary_output_handles_long_destination_names_within_name_max() {
        let dir = tempfile::tempdir().unwrap();
        let long_name = format!("{}.parquet", "x".repeat(230));
        let dest = dir.path().join(&long_name);
        let mut temp = TemporaryOutput::create(&dest).unwrap();
        let temp_name = temp.path.file_name().unwrap().to_string_lossy();
        assert!(
            temp_name.len() <= 255,
            "temp filename {} bytes exceeded NAME_MAX",
            temp_name.len()
        );
        let mut writer = BoundedBufWriter::new(temp.take_file(), 1024);
        writer.write_all(b"hello").unwrap();
        let file = writer.into_flushed_file(&temp.path).unwrap();
        temp.persist_file(file, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"hello");
        assert!(!temp.path.exists());
    }

    #[test]
    fn bounded_buf_writer_enforces_limit_before_buffering_and_drops_without_flushing() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("capped.bin");
        let mut temp = TemporaryOutput::create(&dest).unwrap();
        let temp_path = temp.path.clone();
        let mut writer = BoundedBufWriter::new(temp.take_file(), 10);
        writer.write_all(b"123456").unwrap();
        assert_eq!(writer.state.bytes(), 6);
        let err = writer.write_all(b"78901").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WriteZero);
        assert!(writer.state.limit_exceeded());
        assert_eq!(writer.state.bytes(), 6);
        drop(writer);
        // Buffered 6 bytes must not have been flushed on abort drop.
        assert_eq!(fs::metadata(&temp_path).unwrap().len(), 0);
        drop(temp);
        assert!(!temp_path.exists());
    }
}
